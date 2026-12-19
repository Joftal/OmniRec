import assert from "node:assert/strict";
import test from "node:test";
import {
  ClipContinuityTracker,
  formatOverlapSeconds,
  resolveSafeOverlapMs,
} from "../src/features/media/clipContinuity.ts";

const PLAYBACK = "pb-1";

test("连续看完跨窗口的整段才报告完成，并保留尾部范围", () => {
  const tracker = new ClipContinuityTracker();
  tracker.beginPlayback({ playbackId: PLAYBACK, durationMs: 30_000, startTimelineMs: 0 });
  tracker.play(0);
  tracker.progress(9_000);
  assert.equal(tracker.pause().range?.playing, false);
  tracker.play(9_000);
  tracker.progress(14_500);

  const firstWindow = tracker.endWindow(15_000, 15_000);
  assert.equal(firstWindow.finished, null);
  assert.equal(firstWindow.update.range?.completed, false);

  tracker.beginPlayback({ playbackId: PLAYBACK, durationMs: 30_000, startTimelineMs: 15_000 });
  tracker.play(15_000);
  tracker.progress(29_600);
  const lastWindow = tracker.endWindow(30_000, null);
  assert.equal(lastWindow.update.range?.completed, true);
  assert.equal(lastWindow.finished?.completed, true);
  assert.equal(lastWindow.finished?.tailStartMs, 0);
  assert.equal(lastWindow.finished?.tailEndMs, 30_000);
});

test("拖到结尾不算看完，seek 立即作废完成，回拖后重新看完可恢复", () => {
  const tracker = new ClipContinuityTracker();
  tracker.beginPlayback({ playbackId: PLAYBACK, durationMs: 20_000, startTimelineMs: 0 });
  tracker.play(0);
  tracker.progress(2_000);
  assert.equal(tracker.seekStart().range, null);
  const afterSeek = tracker.seeked(19_500, true);
  assert.equal(afterSeek.range?.startMs, 19_500);
  tracker.progress(20_000);
  assert.equal(tracker.endWindow(20_000, null).finished?.completed, false);

  const fresh = new ClipContinuityTracker();
  fresh.beginPlayback({ playbackId: PLAYBACK, durationMs: 20_000, startTimelineMs: 0 });
  fresh.play(0);
  fresh.progress(19_500);
  assert.equal(fresh.endWindow(20_000, null).finished?.completed, true);

  // 回拖到 6 秒但只看到 12 秒：完成资格已撤销。
  assert.equal(fresh.seekStart().range, null);
  fresh.seeked(6_000, true);
  fresh.progress(12_000);
  assert.equal(fresh.pause().range?.completed, false);
  fresh.play(12_000);
  fresh.progress(19_700);
  const again = fresh.endWindow(20_000, null);
  assert.equal(again.finished?.completed, true);
  assert.equal(again.finished?.tailStartMs, 6_000);
});

test("窗口间缺口与大段进度跳跃不并入连续观看", () => {
  const tracker = new ClipContinuityTracker();
  tracker.beginPlayback({ playbackId: PLAYBACK, durationMs: 30_000, startTimelineMs: 0 });
  tracker.play(0);
  tracker.progress(14_800);
  const split = tracker.endWindow(15_000, 17_000);
  assert.equal(split.finished, null);
  assert.equal(split.update.range, null);
  tracker.beginPlayback({ playbackId: PLAYBACK, durationMs: 30_000, startTimelineMs: 17_000 });
  tracker.play(17_000);
  tracker.progress(29_700);
  assert.equal(tracker.endWindow(30_000, null).finished?.completed, false);

  const broken = new ClipContinuityTracker();
  broken.beginPlayback({ playbackId: "pb-2", durationMs: 20_000, startTimelineMs: 0 });
  broken.play(0);
  broken.progress(5_000);
  const early = broken.endWindow(20_000, null);
  assert.equal(early.finished?.completed, false);
  assert.equal(early.update.range, null);
});

test("自动续窗只对同一播放标识与匹配起点生效", () => {
  const tracker = new ClipContinuityTracker();
  tracker.beginPlayback({ playbackId: "pb-a", durationMs: 600_000, startTimelineMs: 0 });
  tracker.play(0);
  tracker.progress(179_700);
  tracker.endWindow(180_000, 180_000);
  tracker.beginPlayback({ playbackId: "pb-b", durationMs: 600_000, startTimelineMs: 180_000 });
  const reset = tracker.play(180_000);
  assert.equal(reset.playbackId, "pb-b");
  assert.equal(reset.range?.startMs, 180_000);
  assert.equal(reset.range?.coveredToMs, 0);
});

test("只有连续尾部覆盖安全重合时才返回可跳毫秒数", () => {
  const watched = { durationMs: 600_000, tailStartMs: 590_000, tailEndMs: 600_000 };
  assert.equal(resolveSafeOverlapMs(4_530, watched, 900_000), 4_530);
  assert.equal(
    resolveSafeOverlapMs(4_530.9, { durationMs: 600_000, tailStartMs: 0, tailEndMs: 600_000 }, 900_000),
    4_530,
  );
  // 连续尾部只有最后 5 秒：4.53 秒可跳，超过 5 秒不可跳。
  const lastFive = { durationMs: 600_000, tailStartMs: 595_000, tailEndMs: 600_000 };
  assert.equal(resolveSafeOverlapMs(4_530, lastFive, 900_000), 4_530);
  assert.equal(resolveSafeOverlapMs(5_001, lastFive, 900_000), 0);
  // 未连续看到尾、非法值、新片无剩余内容均拒绝。
  assert.equal(resolveSafeOverlapMs(4_530, { ...watched, tailEndMs: 599_000 }, 900_000), 0);
  assert.equal(resolveSafeOverlapMs(0, watched, 900_000), 0);
  assert.equal(resolveSafeOverlapMs(Number.NaN, watched, 900_000), 0);
  assert.equal(resolveSafeOverlapMs(4_530, watched, 4_530), 0);
  // 旧片整段包含在新片开头时，从 0 连续看完仍可跳过整段。
  assert.equal(
    resolveSafeOverlapMs(10_000, { durationMs: 10_000, tailStartMs: 0, tailEndMs: 10_000 }, 12_000),
    10_000,
  );
  assert.equal(formatOverlapSeconds(4_530), "4.53");
  assert.equal(formatOverlapSeconds(2_000), "2");
});

test("连续三段的中间片，只有来自上一段的已看前缀才算看完", () => {
  for (const prefix of [0, 4520]) {
    const tracker = new ClipContinuityTracker();
    tracker.beginPlayback({playbackId: "b", durationMs: 10000, startTimelineMs: 4520, watchedPrefixMs: prefix});
    tracker.play(4520);
    for (let t=4600;t<=9900;t+=100) tracker.progress(t);
    const result = tracker.endWindow(10000,null);
    assert.equal(result.finished?.completed,prefix===4520);
  }
});
