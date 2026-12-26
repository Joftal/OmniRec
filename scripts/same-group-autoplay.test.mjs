import { stripTypeScriptTypes } from "node:module";
import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import {
  ClipContinuityTracker,
  isInitialFrameAlignment,
  resolveSafeOverlapMs,
} from "../src/features/media/clipContinuity.ts";
import { resolveRetainNotice } from "../src/features/media/overlapNotice.ts";
import {
  SameGroupAutoNextGate,
  autoNextClipVersion,
  clipWithPlaybackDuration,
  isAutoNextClipReady,
  pickAutoNextVariant,
  requestSameGroupAutoNext,
  resolveSameGroupNext,
  sortAutoNextClips,
} from "../src/features/media/sameGroupAutoNext.ts";

function clip(id, clipIndex, overrides = {}) {
  return {
    id,
    groupId: "group-1",
    clipIndex,
    clipCount: 3,
    startedAt: 1_000 + clipIndex * 1_000,
    durationMs: 10_000,
    hasFile: true,
    status: "finished",
    postState: "done",
    path: `/media/${id}.mp4`,
    sourcePath: null,
    sourceDeleted: false,
    hasSource: false,
    burnPath: null,
    burnState: "none",
    hasBurn: false,
    ...overrides,
  };
}

function finished(playbackId, overrides = {}) {
  return {
    playbackId,
    durationMs: 10_000,
    completed: true,
    tailStartMs: 0,
    tailEndMs: 10_000,
    coveredToMs: 10_000,
    ...overrides,
  };
}

function currentFor(item, playbackId = `pb-${item.id}`, overrides = {}) {
  return {
    playbackId,
    itemId: item.id,
    variant: "main",
    version: autoNextClipVersion(item),
    item,
    ...overrides,
  };
}

test("主文件实测时长只同步后端会回写的偏差，其他版本不改变分段记录", () => {
  const b = clip("b", 1);
  for (const ms of [0, 9501, 9999, 10000, 10499]) {
    assert.equal(clipWithPlaybackDuration(b, "main", ms), b);
  }
  for (const ms of [9500, 10500]) {
    assert.equal(clipWithPlaybackDuration(b, "main", ms).durationMs, ms);
    assert.equal(clipWithPlaybackDuration(b, "source", ms), b);
    assert.equal(clipWithPlaybackDuration(b, "burn", ms), b);
  }
  assert.equal(clipWithPlaybackDuration({ durationMs: 0 }, "main", 350).durationMs, 350);
});

test("首次从源封装换到较短的主文件后，列表、剧院和连播都使用校准后的时长", async () => {
  const page = readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  // 直接执行剧院的换版入口，以发现只接入普通打开和切段、遗漏换版的回归。
  const helpers = page.slice(page.indexOf("  const requestPlayback ="), page.indexOf("  const openPlay ="));
  const change = page.slice(page.indexOf("  const switchVariant ="), page.indexOf("  const revealSource ="));
  const code = stripTypeScriptTypes(helpers + change);
  for (const [measured, paused, accepted] of [[16_021, true, true], [20_021, false, true], [16_021, true, false]]) {
    const b = clip("b", 1, { durationMs: 22_021, sourcePath: "/media/b.flv", hasSource: true });
    const clips = [clip("a", 0), b, clip("c", 2)];
    let items = clips;
    let group = { id: b.groupId, clips };
    let playing = { item: b, variant: "source" };
    let pending = { kind: "permanent" };
    let request;
    const deps = {
      playing, theaterWriteRef: {}, playSeqRef: { current: 0 }, desiredPlayRef: {},
      finishedWatchRef: {}, playRequestsRef: { current: new Set() },
      replayControls: { current: { variantStart: () => ({ positionMs: 21_000, startPaused: paused }) } },
      playPositionRef: {}, setPlayBusy() {}, changeRemoval(next) { pending = next; }, invalidateAutoNext() {},
      setPlaying: (next) => { playing = next; },
      setItems: (update) => { items = update(items); },
      setTheaterGroup: (update) => { group = update(group); },
      clipWithPlaybackDuration, nextPlaybackSessionId: () => "pb-b",
      mediaPlay: async (...args) => { request = args; return { durationMs: measured }; },
      acceptPlayback: () => accepted, mediaStopVariant: async () => {},
    };
    const switchVariant = new Function(...Object.keys(deps), code + "\nreturn switchVariant;")(...Object.values(deps));
    await switchVariant("main");
    assert.equal(pending, null);
    if (!accepted) {
      assert.equal(playing.item, b);
      assert.equal(items, clips);
      assert.equal(group.clips, clips);
      continue;
    }
    const fresh = { ...b, durationMs: measured };
    assert.deepEqual(playing.item, fresh);
    assert.equal(playing.startPaused, paused);
    assert.deepEqual(request, ["b", 21_000, "main", { resumeVariant: true }]);
    assert.deepEqual(items, [clips[0], fresh, clips[2]]);
    assert.deepEqual(group.clips, items);
    const done = finished(playing.playbackId, { durationMs: measured, tailEndMs: measured, coveredToMs: measured });
    const actions = [];
    await requestSameGroupAutoNext({
      gate: new SameGroupAutoNextGate(),
      isEnabled: () => true,
      getCurrent: () => currentFor(playing.item, playing.playbackId),
      getFinished: () => done,
      loadGroup: async () => [clips[0], fresh, clips[2]],
      openNext: (next) => { actions.push(next.id); },
      onNotice: (notice) => actions.push(notice.kind),
    });
    assert.deepEqual(actions, ["c"]);
  }
});

test("三段连播时 1 毫秒的容器取整差异不阻止下一段，真正的文件变更仍阻止连播", async () => {
  const b = clip("b", 1, { durationMs: 22037, size: 606400 });
  const current = currentFor(clipWithPlaybackDuration(b, "main", 22036));
  const done = finished(current.playbackId, { durationMs: 22036, tailEndMs: 22036, coveredToMs: 22036 });
  for (const fresh of [b, { ...b, size: b.size + 1 }, { ...b, durationMs: 22036 }]) {
    const actions = [];
    await requestSameGroupAutoNext({
      gate: new SameGroupAutoNextGate(),
      isEnabled: () => true,
      getCurrent: () => current,
      getFinished: () => done,
      loadGroup: async () => [clip("a", 0), fresh, clip("c", 2)],
      openNext: (next) => { actions.push(next.id); },
      onNotice: (notice) => actions.push(notice.kind),
    });
    assert.deepEqual(actions, fresh === b ? ["c"] : ["missing"]);
  }
});

test("A07 三段同场按 clipIndex 依次连播，最后一段停止且不受输入顺序/标题影响", () => {
  const a = clip("a", 0, { title: "同一标题" });
  const b = clip("b", 1, { title: "同一标题", splitReason: "duration" });
  const c = clip("c", 2, { title: "同一标题", splitReason: "size" });
  const shuffled = [c, a, b];
  assert.deepEqual(sortAutoNextClips(shuffled).map((item) => item.id), ["a", "b", "c"]);
  assert.equal(resolveSameGroupNext("group-1", shuffled, "a").kind, "next");
  assert.equal(resolveSameGroupNext("group-1", shuffled, "a").clip.id, "b");
  assert.equal(resolveSameGroupNext("group-1", shuffled, "b").clip.id, "c");
  assert.deepEqual(resolveSameGroupNext("group-1", shuffled, "c"), { kind: "stop", reason: "last" });
  // 列表顺序不被原地修改
  assert.deepEqual(shuffled.map((item) => item.id), ["c", "a", "b"]);
});

test("A07 换档分段同样属于同场，短尾段和不同分割原因不阻断相邻连播", () => {
  const low = clip("low", 0, { splitReason: "quality", durationMs: 2_000 });
  const high = clip("high", 1, { splitReason: "quality", durationMs: 60_000 });
  const tail = clip("tail", 2, { splitReason: "duration", durationMs: 1_200 });
  assert.equal(resolveSameGroupNext("group-1", [low, high, tail], "low").clip.id, "high");
  assert.equal(resolveSameGroupNext("group-1", [low, high, tail], "high").clip.id, "tail");
  assert.equal(resolveSameGroupNext("group-1", [low, high, tail], "tail").kind, "stop");
});

test("A07/A08 单文件、导入文件、合并成片与存疑分组不自动串接", () => {
  const single = [clip("solo", 0, { clipCount: 1, groupId: "solo" })];
  assert.equal(resolveSameGroupNext("solo", single, "solo").kind, "stop");
  const merged = [clip("merged", 0, { clipCount: 1, groupId: null })];
  assert.equal(resolveSameGroupNext("merged", merged, "merged").kind, "stop");
  assert.equal(
    resolveSameGroupNext("group-1", [clip("a", 0), clip("b", 1, { groupId: "other" })], "a").kind,
    "stop",
  );
  assert.equal(
    resolveSameGroupNext("group-1", [clip("a", 0), clip("b", 0)], "a").kind,
    "stop",
  );
  assert.equal(
    resolveSameGroupNext("group-1", [clip("a", 0), clip("b", 1, { clipCount: 4 })], "a").kind,
    "stop",
  );
  // 当前段之前缺片（分组本身不可信）时静默停止。
  assert.equal(
    resolveSameGroupNext("group-1", [clip("b", 1, { clipCount: 2 }), clip("c", 2, { clipCount: 2 })], "b").kind,
    "stop",
  );
});

test("A08 A 后缺 B 或 B 未就绪时停在 A 并报告 missing，即使 C 存在也不跳过", () => {
  // B 行已缺失，只剩 A0、C2；不是把数组相邻的 C 当作下一段。
  const a = clip("a", 0, { clipCount: 2 });
  const c = clip("c", 2, { clipCount: 2 });
  const gap = resolveSameGroupNext("group-1", [a, c], "a");
  assert.equal(gap.kind, "missing");
  assert.notEqual(gap.kind, "next");
  assert.equal(gap.clip, undefined);
  assert.equal(gap.nextClipId, "c");

  for (const unready of [
    clip("b", 1, { hasFile: false }),
    clip("b", 1, { status: "recording" }),
    ...["recording", "posting", "sealed", "validating", "committing", "failed"].map((postState) => clip("b", 1, { postState })),
    clip("b", 1, { status: "failed" }),
  ]) {
    assert.equal(isAutoNextClipReady(unready), false);
    const result = resolveSameGroupNext("group-1", [clip("a", 0), unready, clip("c", 2)], "a");
    assert.equal(result.kind, "missing");
    assert.equal(result.nextClipId, "b");
  }
  // 回到主文件/正常完成后 C 可以继续。
  assert.equal(resolveSameGroupNext("group-1", [clip("a", 0), clip("b", 1), clip("c", 2)], "b").clip.id, "c");
  // B 是最后一条记录但分组声明还有后续（不完整分组）时也停在 A。
  assert.equal(
    resolveSameGroupNext("group-1", [clip("a", 0, { clipCount: 2 })], "a").kind,
    "stop",
  );
});

test("A07 自动切段沿用版本选择：源封装/烧录版有则保持，否则回落主文件", () => {
  const withSource = clip("b", 1, { hasSource: true });
  const withBoth = clip("b", 1, { hasSource: true, hasBurn: true });
  const plain = clip("b", 1);
  assert.equal(pickAutoNextVariant("main", withBoth), "main");
  assert.equal(pickAutoNextVariant("source", withSource), "source");
  assert.equal(pickAutoNextVariant("source", plain), "main");
  assert.equal(pickAutoNextVariant("burn", withBoth), "burn");
  assert.equal(pickAutoNextVariant("burn", withSource), "main");
});

test("A07/A08 每次自然播完只请求一次，关闭/重复完成不触发，等待中失效不打开下一段", async () => {
  const a = clip("a", 0);
  const b = clip("b", 1);
  const c = clip("c", 2);
  const playbackId = "pb-a";
  const done = finished(playbackId);
  let current = currentFor(a, playbackId);
  let finishedNow = done;
  let enabled = true;
  let openings = 0;
  const notices = [];
  const gate = new SameGroupAutoNextGate();
  const input = {
    gate,
    isEnabled: () => enabled,
    getCurrent: () => current,
    getFinished: (id) => (finishedNow?.playbackId === id ? finishedNow : null),
    loadGroup: async () => [a, b, c],
    openNext: async (next, context) => {
      openings += 1;
      assert.equal(next.id, "b");
      assert.equal(context.nextVersion, autoNextClipVersion(b));
      assert.equal(context.isActive(), true);
    },
    onNotice: (notice) => notices.push(notice),
  };
  await requestSameGroupAutoNext(input);
  await requestSameGroupAutoNext(input);
  assert.equal(openings, 1, "同一自然播完事件只请求一次");
  assert.deepEqual(notices, []);

  // 关闭连播不追溯已播完的段。
  const offGate = new SameGroupAutoNextGate();
  enabled = false;
  await requestSameGroupAutoNext({ ...input, gate: offGate });
  assert.equal(openings, 1);

  // 开启后必须等待下一次完整播完；新一轮完成事件放行。
  enabled = true;
  finishedNow = finished(playbackId, { coveredToMs: 10_000 });
  await requestSameGroupAutoNext({ ...input, gate: offGate });
  assert.equal(openings, 2);

  // 等待完整分组期间用户回拖/手动切段/关闭连播：旧请求不打开画面也不写提示。
  const pendingGate = new SameGroupAutoNextGate();
  let releaseLoad;
  const pendingOpenings = [];
  const pendingNotices = [];
  let liveCurrent = currentFor(a, "pb-pending");
  let liveFinished = finished("pb-pending");
  let liveEnabled = true;
  const pending = requestSameGroupAutoNext({
    gate: pendingGate,
    isEnabled: () => liveEnabled,
    getCurrent: () => liveCurrent,
    getFinished: (id) => (liveFinished?.playbackId === id ? liveFinished : null),
    loadGroup: () =>
      new Promise((resolve) => {
        releaseLoad = () => resolve([a, b, c]);
      }),
    openNext: (next, context) => {
      pendingOpenings.push({ next, active: context.isActive() });
    },
    onNotice: (notice) => pendingNotices.push(notice),
  });
  pendingGate.invalidate();
  releaseLoad();
  await pending;
  assert.equal(pendingOpenings.length, 0);
  assert.equal(pendingNotices.length, 0);

  // 播放实例/版本在分组请求返回前变化也不得抢回画面。
  for (const mutate of [
    () => {
      liveCurrent = { ...liveCurrent, playbackId: "pb-other" };
    },
    () => {
      liveCurrent = { ...liveCurrent, version: autoNextClipVersion({ ...a, burnPath: "/new.mp4", hasBurn: true }) };
    },
    () => {
      liveFinished = finished("pb-pending-2");
    },
    () => {
      liveEnabled = false;
    },
  ]) {
    const loopGate = new SameGroupAutoNextGate();
    liveCurrent = currentFor(a, "pb-pending");
    liveFinished = finished("pb-pending");
    liveEnabled = true;
    let release;
    let opened = 0;
    const task = requestSameGroupAutoNext({
      gate: loopGate,
      isEnabled: () => liveEnabled,
      getCurrent: () => liveCurrent,
      getFinished: (id) => (liveFinished?.playbackId === id ? liveFinished : null),
      loadGroup: () => new Promise((resolve) => (release = () => resolve([a, b, c]))),
      openNext: () => {
        opened += 1;
      },
      onNotice: () => assert.fail("失效请求不应显示提示"),
    });
    mutate();
    release();
    await task;
    assert.equal(opened, 0);
  }
});

test("A08 缺中段/加载失败显示对应提示，打开下一段出错给手动入口且不跨段重试", async () => {
  const a = clip("a", 0, { clipCount: 2 });
  const c = clip("c", 2, { clipCount: 2 });
  const run = async ({ group, open, load }) => {
    const notices = [];
    const gate = new SameGroupAutoNextGate();
    const current = currentFor(a, "pb-a");
    const done = finished("pb-a");
    await requestSameGroupAutoNext({
      gate,
      isEnabled: () => true,
      getCurrent: () => current,
      getFinished: (id) => (id === "pb-a" ? done : null),
      loadGroup: load ?? (async () => group),
      openNext: open ?? (() => assert.fail("缺件时不能自动打开任何段")),
      onNotice: (notice) => notices.push(notice),
    });
    return notices;
  };
  assert.deepEqual(await run({ group: [a, c] }), [{ kind: "missing", playbackId: "pb-a" }]);
  assert.deepEqual(
    await run({ group: [a, c], load: async () => Promise.reject(new Error("offline")) }),
    [{ kind: "failed", playbackId: "pb-a" }],
  );

  let attempts = 0;
  const [failure] = await run({
    group: [clip("a", 0), clip("b", 1), clip("c", 2)],
    open: async (next) => {
      attempts += 1;
      assert.equal(next.id, "b");
      throw new Error("open failed");
    },
  });
  assert.equal(attempts, 1, "打开失败不自动重试其他段");
  assert.deepEqual(failure, { kind: "failed", playbackId: "pb-a" });
});

test("A07/A08 门禁按播放实例/文件版本/当前完成事件失效，重播后新完成事件可重新请求", () => {
  const a = clip("a", 0);
  const gate = new SameGroupAutoNextGate();
  const snapshot = currentFor(a, "pb-a");
  const first = finished("pb-a");
  const token = gate.begin({ enabled: true, finished: first, current: snapshot });
  assert.ok(token);
  assert.equal(gate.begin({ enabled: true, finished: first, current: snapshot }), null);
  assert.equal(
    gate.isActive({ token, enabled: true, finished: first, current: snapshot }),
    true,
  );
  assert.equal(
    gate.isActive({
      token,
      enabled: true,
      finished: first,
      current: { ...snapshot, variant: "source" },
    }),
    false,
  );
  assert.equal(
    gate.isActive({
      token,
      enabled: true,
      finished: first,
      current: { ...snapshot, version: autoNextClipVersion({ ...a, path: "/changed.mp4" }) },
    }),
    false,
  );
  gate.invalidate();
  assert.equal(
    gate.isActive({ token, enabled: true, finished: first, current: snapshot }),
    false,
  );
  // 回拖/重播后重新完整看完会生成新的完成对象，可开启下一次请求。
  const again = finished("pb-a");
  const retried = gate.begin({ enabled: true, finished: again, current: snapshot });
  assert.ok(retried);
  assert.equal(
    gate.isActive({ token: retried, enabled: true, finished: again, current: snapshot }),
    true,
  );
  assert.equal(
    gate.begin({
      enabled: true,
      finished: finished("pb-a", { completed: false, tailStartMs: null, tailEndMs: null }),
      current: snapshot,
    }),
    null,
  );
});

test("A07 三段连播：中间段安全跳过已看前缀只抵扣一次，完整看完后仍可接 C", () => {
  const aFinished = finished("pb-a", { durationMs: 10_000, tailStartMs: 0, tailEndMs: 10_000 });
  assert.equal(resolveSafeOverlapMs(4_520, aFinished, 10_000), 4_520);

  const tracker = new ClipContinuityTracker();
  tracker.beginPlayback({
    playbackId: "pb-b",
    durationMs: 10_000,
    startTimelineMs: 4_520,
    watchedPrefixMs: 4_520,
  });
  tracker.play(4_520);
  tracker.progress(9_900);
  const bDone = tracker.endWindow(10_000, null);
  assert.equal(bDone.finished?.completed, true);
  assert.equal(bDone.finished?.tailStartMs, 4_520);
  // B 从 4.52 秒看到尾，安全尾部覆盖到结尾，C 仍可安全跳过重合。
  assert.equal(resolveSafeOverlapMs(4_520, bDone.finished, 10_000), 4_520);

  // 同为跳过前缀，B 剩余内容不足重合长度时不能掩盖没看过的尾部。
  assert.equal(
    resolveSafeOverlapMs(
      5_000,
      { durationMs: 8_000, tailStartMs: 4_520, tailEndMs: 8_000 },
      10_000,
    ),
    0,
  );

  // 长文件内部窗口结束只续播本文件，不报告整段完成。
  const long = new ClipContinuityTracker();
  long.beginPlayback({ playbackId: "pb-long", durationMs: 600_000, startTimelineMs: 0 });
  long.play(0);
  long.progress(179_700);
  const windowEnd = long.endWindow(180_000, 180_000);
  assert.equal(windowEnd.finished, null);
  long.beginPlayback({
    playbackId: "pb-long",
    durationMs: 600_000,
    startTimelineMs: 180_000,
    preserveCoverage: true,
  });
  long.play(180_000);
  long.progress(599_700);
  assert.equal(long.endWindow(600_000, null).finished?.completed, true);
});

test("自动切段只在弹幕保护/不安全且命中保留条件时说明原因", () => {
  const base = {
    manualNext: false,
    autoNext: true,
    variant: "main",
    skippedMs: 0,
    confirmedOverlap: true,
    chatProtected: true,
    prevClip: 1,
    nextClip: 2,
  };
  assert.deepEqual(resolveRetainNotice(base), { kind: "protected", prev: 1, next: 2 });
  assert.deepEqual(resolveRetainNotice({ ...base, chatProtected: false }), {
    kind: "unsafe",
    prev: 1,
    next: 2,
  });
  assert.equal(resolveRetainNotice({ ...base, confirmedOverlap: false }), null);
  assert.equal(resolveRetainNotice({ ...base, skippedMs: 4_520 }), null);
  assert.equal(resolveRetainNotice({ ...base, variant: "source" }), null);
});

test("A07/A08 源码接线：播放器开关复用 App 持久设置，仅主文件可核对重合，关闭/动作会废弃请求", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const room = read("../src/features/media/RoomRecordingsPage.tsx");
  const app = read("../src/App.tsx");
  const autoPlay = read("../src/features/settings/autoPlayPreference.ts");
  const player = read("../src/features/watch/Player.tsx");
  assert.match(room, /requestSameGroupAutoNext<MediaItem>/);
  assert.match(room, /autoNext: \{\s*\.\.\.context,\s*isActive: \(\) => context\.isActive\(\) && stillSameNext\(\),/);
  assert.match(room, /switchClip\(next, \{\s*allowOverlap: true,/);
  assert.match(room, /if \(auto && !autoStillActive\(\)\)/);
  assert.match(room, /previous\.variant === "main" && variant === "main"/);
  assert.match(room, /replayStopReason\(/);
  assert.match(room, /media\.autoNextFailed/);
  assert.match(room, /settings\.autoPlaySameGroup/);
  assert.match(room, /settings\.autoPlaySameGroupHint/);
  assert.match(room, /onAutoPlaySameGroupChange/);
  assert.doesNotMatch(room, /setDanmakuOn\(playing\.variant !== "burn"\)/);
  assert.match(room, /playbackRate=\{playbackRate\}/);
  assert.match(app, /autoPlaySameGroup=\{autoPlaySameGroup\}/);
  assert.match(app, /createAutoPlayPreferenceController\(/);
  assert.match(autoPlay, /changedKeys: \["autoPlaySameGroup"\]/);
  assert.match(autoPlay, /confirmation\.rememberConfirmedFields\(/);
  assert.match(autoPlay, /confirmation\.beginRead\(\)/);
  assert.match(autoPlay, /confirmation\.applyRead\(\s*fresh, token, \["autoPlaySameGroup"\], failedOrder,/);
  assert.match(player, /if \(localMetaRef\.current\.vod\) \{\s*emitWatchUpdate\(continuityRef\.current!\.interrupt\(\)\);/);
  assert.match(player, /video\.playbackRate = playbackRate/);
});

test("斗鱼首帧从零自动对齐到 220ms 保留连续播放，显式拖动仍按跳转处理", () => {
  assert.equal(isInitialFrameAlignment(0.22, 0, null), true);
  assert.equal(isInitialFrameAlignment(0.22, 0, 0.22), false);
  assert.equal(isInitialFrameAlignment(0.22, 12, null), false);
  assert.equal(isInitialFrameAlignment(4, 0, null), false);
  const tracker = new ClipContinuityTracker();
  tracker.beginPlayback({ playbackId: "a", durationMs: 43400, startTimelineMs: 0 });
  tracker.play(0);
  tracker.progress(220);
  tracker.progress(43100);
  tracker.pause();
  assert.equal(tracker.endWindow(43400, null).finished.completed, true);
});
