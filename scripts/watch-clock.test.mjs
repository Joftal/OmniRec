import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { WatchClockStore } from "../src/features/watch/watchClock.ts";
import {
  WatchDiagnostics,
  anonymousRoomCode,
  classifySourceReload,
} from "../src/features/watch/watchDiagnostics.ts";

const EPSILON = 0.01;

function assertMs(actual, expected, message) {
  assert.ok(
    Math.abs(actual - expected) <= EPSILON,
    `${message ?? "elapsed"}: expected ${expected}ms, got ${actual}ms`,
  );
}

function fakeClock(initial = 0) {
  let now = initial;
  const store = new WatchClockStore({ now: () => now });
  return {
    store,
    now: () => now,
    set: (value) => {
      now = value;
    },
    advance: (ms) => {
      now += ms;
    },
  };
}

function source(overrides = {}) {
  return {
    url: "local-a",
    requestedQn: 0,
    line: null,
    preferredLine: null,
    status: "playing",
    retryAt: null,
    ...overrides,
  };
}

test("W1 four rooms keep independent timing across source rebuilds, same-url reloads and late old events", () => {
  const clock = fakeClock();
  const { store } = clock;
  const rooms = ["douyu", "bili", "huya", "douyin"];
  store.syncRooms(rooms);
  const bindings = Object.fromEntries(rooms.map((room) => [room, store.get(room).bindMedia()]));

  // 四格先稳定播放 7 秒。
  let now = 7_000;
  clock.set(now);
  for (const room of rooms) {
    bindings[room].play(0, 0, 1);
    bindings[room].sample(now, 7, 1);
    assertMs(store.getElapsedMs(room), 7_000, `${room} initial 7s`);
  }

  const douyuClock = store.get("douyu");
  const douyuOpenGeneration = douyuClock.openGeneration;
  const oldDouyu = bindings.douyu;
  oldDouyu.detach(now, 7, 1);
  assert.equal(oldDouyu.active, false);
  assertMs(store.getElapsedMs("douyu"), 7_000, "douyu frozen on old media detach");

  // 只重建斗鱼：等待 3 秒里没有媒体实例，之后重新播放 2 秒。
  clock.set(8_229);
  assertMs(store.getElapsedMs("douyu"), 7_000, "waiting keeps accumulated value");
  const newDouyu = store.get("douyu").bindMedia();
  assert.equal(store.get("douyu").openGeneration, douyuOpenGeneration, "same room open generation");
  assert.equal(newDouyu.mediaGeneration, oldDouyu.mediaGeneration + 1);
  clock.set(10_000);
  newDouyu.play(clock.now(), 0, 1);
  clock.set(12_000);
  newDouyu.sample(clock.now(), 2, 1);
  assertMs(store.getElapsedMs("douyu"), 9_000, "7s + 2s, wait not counted");

  // 其余三格持续播放不受影响。
  for (const room of ["bili", "huya", "douyin"]) {
    bindings[room].sample(12_000, 12, 1);
    assertMs(store.getElapsedMs(room), 12_000, `${room} unaffected`);
  }

  // 旧斗鱼实例迟到的 play/sample/waiting/pause/detach 一律丢弃。
  const snapshot = store.getElapsedMs("douyu");
  oldDouyu.play(13_000, 0, 1);
  oldDouyu.sample(14_000, 5, 1);
  oldDouyu.waiting(15_000, 5, 1);
  oldDouyu.pause(16_000, 5, 1);
  oldDouyu.detach(17_000, 5, 1);
  assertMs(store.getElapsedMs("douyu"), snapshot, "stale binding ignored");
  assert.equal(newDouyu.active, true, "new binding remains active");

  // 分别重建其余三格（换画质/换线路/自动重连）：各自保留，互不影响。
  const rebuilt = { ...bindings };
  const rebuildRoom = (room, causeAt, sampleAt, mediaAfter) => {
    const previous = rebuilt[room];
    const before = store.getElapsedMs(room);
    previous.detach(causeAt, mediaAfter[room].detachMedia, 1);
    assertMs(store.getElapsedMs(room), before, `${room} preserved on source change`);
    const next = store.get(room).bindMedia();
    rebuilt[room] = next;
    next.play(causeAt, 0, 1);
    for (const other of rooms) {
      if (other === room) {
        next.sample(sampleAt, mediaAfter[room].sampleMedia, 1);
      } else if (other === "douyu") {
        newDouyu.sample(sampleAt, mediaAfter.douyu, 1);
      } else {
        rebuilt[other].sample(sampleAt, mediaAfter[other], 1);
      }
    }
    assertMs(store.getElapsedMs(room), before + (sampleAt - causeAt), `${room} resumes accumulating`);
  };

  // 12s 重建 bili（换画质），14s 重建 huya（换线路），16s 重建 douyin（自动重连）。
  rebuildRoom("bili", 12_000, 14_000, { bili: { detachMedia: 12, sampleMedia: 2 }, huya: 14, douyin: 14, douyu: 4 });
  assertMs(store.getElapsedMs("douyu"), 11_000, "douyu continues while bili rebuilds");
  assertMs(store.getElapsedMs("huya"), 14_000, "huya unaffected by bili rebuild");
  assertMs(store.getElapsedMs("douyin"), 14_000, "douyin unaffected by bili rebuild");
  rebuildRoom("huya", 14_000, 16_000, { huya: { detachMedia: 14, sampleMedia: 2 }, bili: 4, douyin: 16, douyu: 6 });
  assertMs(store.getElapsedMs("bili"), 16_000, "bili unaffected by huya rebuild");
  rebuildRoom("douyin", 16_000, 18_000, { douyin: { detachMedia: 16, sampleMedia: 2 }, bili: 6, huya: 4, douyu: 8 });
  assertMs(store.getElapsedMs("bili"), 18_000, "bili continues after douyin rebuild");
  assertMs(store.getElapsedMs("huya"), 18_000, "huya continues after douyin rebuild");
  assertMs(store.getElapsedMs("douyu"), 15_000, "douyu elapsed 7s + 8s");

  // 同地址 reloadKey：播放器实例重建但房间代次/累计值不变。
  const reloadClockBefore = store.get("douyu");
  const reloadBefore = reloadClockBefore.elapsedMs();
  const reloadGeneration = newDouyu.mediaGeneration;
  const reloaded = reloadClockBefore.bindMedia();
  assert.equal(reloadClockBefore.openGeneration, douyuOpenGeneration);
  assert.equal(reloaded.mediaGeneration, reloadGeneration + 1);
  assertMs(reloaded.room.elapsedMs(), reloadBefore, "same-url reload keeps elapsed");
  reloaded.play(18_000, 0, 1);
  reloaded.sample(20_000, 2, 1);
  assertMs(reloadClockBefore.elapsedMs(), reloadBefore + 2_000, "same-url reload continues");

  // 交换格子只改变布局，不结束/重置房间计时；时钟按 roomId 存在。
  const remainingBefore = store.getElapsedMs("huya");
  const remainingClock = store.get("huya");
  store.syncRooms(["douyin", "bili", "douyu", "huya"]);
  assert.equal(store.get("huya"), remainingClock);
  assert.equal(remainingClock.roomId, "huya");
  assert.equal(store.activeRoomIds().length, 4);
  assertMs(store.getElapsedMs("huya"), remainingBefore, "swap does not touch clocks");
});

test("W1 reload diagnostics distinguish cause, expose only anonymous identifiers, and summarize state changes", () => {
  const roomId = "https://live.example/secret-room?token=SHOULD_NOT_LEAK";
  const events = [];
  const diagnostics = new WatchDiagnostics({ sink: (event) => events.push(event), maxEvents: 5 });

  assert.equal(classifySourceReload(null, source(), null, false), "open");
  assert.equal(
    classifySourceReload(source({ url: "a" }), source({ url: "b", requestedQn: 10000 }), null),
    "quality-change",
  );
  assert.equal(
    classifySourceReload(source({ url: "a" }), source({ url: "b", line: "line-2" }), null),
    "line-change",
  );
  assert.equal(
    classifySourceReload(source({ url: "a" }), source({ url: "b", line: "line-2" }), "manual-retry"),
    "manual-retry",
  );
  assert.equal(
    classifySourceReload(source({ url: "a" }), source({ url: "b" }), null, true),
    "auto-reconnect",
  );
  assert.equal(
    classifySourceReload(source({ url: "a", status: "live" }), source({ url: "b", status: "reconnecting" }), null),
    "auto-reconnect",
  );
  assert.equal(
    classifySourceReload(source({ url: "a", status: "reconnecting" }), source({ url: "b", status: "live" }), null),
    "auto-reconnect",
  );
  assert.equal(
    classifySourceReload(source({ url: "a" }), source({ url: "b" }), null),
    "source-change",
  );

  diagnostics.noteReloadIntent(roomId, "quality-change");
  assert.equal(diagnostics.consumeReloadIntent(roomId), "quality-change");
  assert.equal(diagnostics.consumeReloadIntent(roomId), null, "pending intent consumed once");

  const code = anonymousRoomCode(roomId);
  assert.match(code, /^room-[0-9a-f]{8}$/);
  assert.equal(anonymousRoomCode(roomId), code);
  assert.notEqual(anonymousRoomCode("another-room"), code);
  assert.ok(!code.includes("secret-room"));

  const bind = diagnostics.recordBind({
    roomId,
    openGeneration: 1,
    mediaGeneration: 1,
    cause: "quality-change",
    state: "idle",
    elapsedMs: 7_000,
    // 额外敏感字段即使被传入也不能落盘。
    url: "http://127.0.0.1/secret.m3u8",
    title: "private title",
  });
  assert.equal(bind.kind, "bind");
  assert.equal(bind.cause, "quality-change");
  assert.equal(bind.room, code);
  assert.equal(bind.elapsedMs, 7_000);
  assert.equal(diagnostics.recordState({
    roomId,
    openGeneration: 1,
    mediaGeneration: 1,
    state: "playing",
    mediaPosMs: 1500.4,
    elapsedMs: 7_000,
  })?.kind, "state");
  assert.equal(
    diagnostics.recordState({
      roomId,
      openGeneration: 1,
      mediaGeneration: 1,
      state: "playing",
      mediaPosMs: 1750,
      elapsedMs: 7_250,
    }),
    null,
    "repeated playing state is not logged per sample",
  );
  assert.ok(
    diagnostics.recordState({
      roomId,
      openGeneration: 1,
      mediaGeneration: 1,
      state: "buffering",
      mediaPosMs: 1800,
      elapsedMs: 7_250,
    }),
  );
  assert.ok(
    diagnostics.recordState({
      roomId,
      openGeneration: 1,
      mediaGeneration: 1,
      state: "playing",
      mediaPosMs: 1800,
      elapsedMs: 7_250,
    }),
  );
  diagnostics.recordRecovery({
    roomId,
    openGeneration: 1,
    mediaGeneration: 1,
    cause: "watchdog-reload",
    state: "buffering",
    mediaPosMs: 1800,
    elapsedMs: 7_250,
  });
  diagnostics.recordRecovery({
    roomId,
    openGeneration: 1,
    mediaGeneration: 2,
    cause: "hls-media-recovery",
    state: "playing",
    mediaPosMs: 100,
    elapsedMs: 7_250,
  });
  const serialized = JSON.stringify(events);
  assert.ok(!serialized.includes("secret-room"));
  assert.ok(!serialized.includes("SHOULD_NOT_LEAK"));
  assert.ok(!serialized.includes("127.0.0.1"));
  assert.ok(!serialized.includes("private title"));
  assert.ok(!serialized.includes(roomId));
  assert.equal(events.length, 6, "sink receives every emitted diagnostic event");
  const ring = diagnostics.getEvents();
  assert.equal(ring.length, 5, "ring keeps bounded recent events");
  assert.equal(ring[0].sequence, 2, "oldest ring event was trimmed");
  assert.ok(events.every((event, index) => event.sequence < (events[index + 1]?.sequence ?? Infinity)));
});

test("W2 7s play + 3s wait + 2s play accumulates 9 seconds with millisecond precision", () => {
  const clock = fakeClock();
  const binding = clock.store.ensureOpen("room").bindMedia();

  binding.play(0, 100, 1);
  binding.sample(7_000, 107, 1);
  assertMs(binding.room.elapsedMs(), 7_000);

  // 等待：冻结到最后一个可信播放点；等待期间任何时间都不计入。
  binding.waiting(7_000, 107, 1);
  clock.set(10_000);
  binding.sample(10_000, 107, 1);
  assertMs(binding.room.elapsedMs(), 7_000, "waiting not counted");

  // 恢复播放：play 只建立基准，之后按媒体进度累计 2 秒。
  binding.play(10_000, 107, 1);
  assertMs(binding.room.elapsedMs(), 7_000, "resume baseline adds nothing");
  binding.sample(12_000, 109, 1);
  assertMs(binding.room.elapsedMs(), 9_000);

  // 毫秒余量：连续段内不做逐样本取整。
  const fractional = clock.store.ensureOpen("fractional").bindMedia();
  fractional.play(0, 0, 1);
  fractional.sample(333.3, 0.3333, 1);
  assertMs(fractional.room.elapsedMs(), 333.3);
  fractional.sample(1_000.7, 1.0007, 1);
  assertMs(fractional.room.elapsedMs(), 1_000.7);
});

test("W2 pause/buffering/error/end freeze, actual media progress caps elapsed, and rate changes settle old segments", () => {
  const clock = fakeClock();
  const binding = clock.store.ensureOpen("limits").bindMedia();
  binding.play(0, 0, 1);
  // 墙钟过 10 秒但媒体只前进了 3 秒：按实际进度限幅。
  binding.sample(10_000, 3, 1);
  assertMs(binding.room.elapsedMs(), 3_000, "media progress caps elapsed");
  binding.sample(12_000, 3, 1);
  assertMs(binding.room.elapsedMs(), 3_000, "stalled progress adds nothing");
  binding.sample(14_000, 5, 1);
  assertMs(binding.room.elapsedMs(), 5_000);

  // 暂停事件使用当前媒体位置结算到最后可信点，之后重复 pause/等待/错误都不加。
  binding.pause(14_500, 5.5, 1);
  assertMs(binding.room.elapsedMs(), 5_500);
  binding.pause(20_000, 5.5, 1);
  binding.sample(25_000, 9, 1);
  assertMs(binding.room.elapsedMs(), 5_500, "frozen while paused");

  // 恢复播放；重复 waiting 在等待期间不累计。
  binding.play(25_000, 5.5, 1);
  binding.sample(26_000, 6.5, 1);
  assertMs(binding.room.elapsedMs(), 6_500);
  binding.waiting(26_000, 6.5, 1);
  binding.waiting(28_000, 6.5, 1);
  assertMs(binding.room.elapsedMs(), 6_500);

  // 变速：2x 播放 5 秒等于 5 秒实际时间（媒体进度 10 秒 / 2）。
  const rateClock = fakeClock();
  const rateBinding = rateClock.store.ensureOpen("rate").bindMedia();
  rateBinding.play(0, 0, 2);
  rateBinding.sample(5_000, 10, 2);
  assertMs(rateBinding.room.elapsedMs(), 5_000);
  rateBinding.rateChange(5_000, 10, 1);
  assertMs(rateBinding.room.elapsedMs(), 5_000, "rate change settles old segment");
  rateBinding.sample(6_500, 11.5, 1);
  assertMs(rateBinding.room.elapsedMs(), 6_500);

  // 错误/结束同样冻结并保持已展示数值不减小。
  rateBinding.error(7_000, 12, 1);
  assertMs(rateBinding.room.elapsedMs(), 7_000);
  rateBinding.ended(9_000, 12, 1);
  rateBinding.sample(10_000, 20, 1);
  assertMs(rateBinding.room.elapsedMs(), 7_000, "ended stays frozen");
});

test("W2 hidden throttling, background pause, sleep wake, seek and live jump only add evidenced playback", () => {
  const hidden = fakeClock();
  const binding = hidden.store.ensureOpen("hidden").bindMedia();
  binding.play(0, 0, 1);
  binding.sample(5_000, 5, 1);
  assertMs(binding.room.elapsedMs(), 5_000);

  // 最小化 120 秒：播放器实际前进 110 秒（10 秒缓冲），降频期间没有采样回调。
  hidden.set(125_000);
  binding.sample(125_000, 115, 1);
  assertMs(binding.room.elapsedMs(), 115_000, "counts 5s + 110s evidence, not all 120s wait");
  hidden.set(126_000);
  binding.sample(126_000, 116, 1);
  assertMs(binding.room.elapsedMs(), 116_000, "baseline rebuilt after throttled gap");

  // 后台暂停/系统休眠：媒体进度没有前进，只结算到最后可信点。
  const sleep = fakeClock();
  const sleepBinding = sleep.store.ensureOpen("sleep").bindMedia();
  sleepBinding.play(0, 0, 1);
  sleepBinding.sample(4_000, 4, 1);
  assertMs(sleepBinding.room.elapsedMs(), 4_000);
  sleep.set(124_000);
  sleepBinding.sample(124_000, 4.2, 1);
  assertMs(sleepBinding.room.elapsedMs(), 4_200, "sleep span not counted");
  sleep.set(125_000);
  sleepBinding.sample(125_000, 5.2, 1);
  assertMs(sleepBinding.room.elapsedMs(), 5_200, "resumes after sleep with new baseline");

  // 媒体时间回退（未触发 seek 事件）也不能让已展示值减小。
  const rewind = fakeClock();
  const rewindBinding = rewind.store.ensureOpen("rewind").bindMedia();
  rewindBinding.play(0, 0, 1);
  rewindBinding.sample(6_000, 6, 1);
  assertMs(rewindBinding.room.elapsedMs(), 6_000);
  rewindBinding.sample(7_000, 1, 1);
  assertMs(rewindBinding.room.elapsedMs(), 6_000, "rewind preserves elapsed");
  rewindBinding.sample(8_000, 2, 1);
  assertMs(rewindBinding.room.elapsedMs(), 7_000, "only new progress adds");

  // 拖动/追直播边缘：只保留跳转前可信值，跳转跨度不计，之后继续累计。
  const jump = fakeClock();
  const jumpBinding = jump.store.ensureOpen("jump").bindMedia();
  jumpBinding.play(0, 0, 1);
  jumpBinding.sample(5_000, 5, 1);
  assertMs(jumpBinding.room.elapsedMs(), 5_000);
  jumpBinding.seekStart(5_200);
  assertMs(jumpBinding.room.elapsedMs(), 5_000, "seek settles at last trusted sample");
  jumpBinding.seeked(9_000, 30, 1, true);
  assertMs(jumpBinding.room.elapsedMs(), 5_000, "seek span not counted");
  jumpBinding.sample(10_000, 31, 1);
  assertMs(jumpBinding.room.elapsedMs(), 6_000);
  // 无 seeking 事件的直播追帧：进度从 1s 跳到 21s，只按墙钟上限累计。
  jumpBinding.sample(11_000, 41, 1);
  assertMs(jumpBinding.room.elapsedMs(), 7_000, "forward jump span not counted");
  jumpBinding.sample(12_000, 42, 1);
  assertMs(jumpBinding.room.elapsedMs(), 8_000);
});

test("W3 swap, reconnect placeholder, explicit close/reopen, leave page, duplicate bindings and stale callbacks", () => {
  const clock = fakeClock();
  const { store } = clock;
  store.syncRooms(["A", "B"]);
  const clockA = store.get("A");
  const clockB = store.get("B");
  const bindingA = clockA.bindMedia();
  const bindingB = clockB.bindMedia();
  bindingA.play(0, 0, 1);
  bindingB.play(0, 0, 1);

  // 交换分屏位置：只改渲染顺序，不重建/关闭房间时钟。
  clock.set(4_000);
  bindingA.sample(4_000, 4, 1);
  bindingB.sample(4_000, 4, 1);
  assertMs(store.getElapsedMs("A"), 4_000);
  assertMs(store.getElapsedMs("B"), 4_000);
  assert.equal(store.get("A"), clockA);
  assert.equal(store.get("B"), clockB);

  // 同房重连：短暂没有 session.url（只有占位/无绑定），不视为关房。
  const generationA = clockA.openGeneration;
  bindingA.detach(4_000, 4, 1);
  clock.set(6_500);
  assertMs(store.getElapsedMs("A"), 4_000, "reconnect placeholder preserves timing");
  assert.equal(store.isOpen("A"), true);
  const reboundA = clockA.bindMedia();
  assert.equal(clockA.openGeneration, generationA, "same open generation across reconnect");
  assert.equal(reboundA.mediaGeneration, bindingA.mediaGeneration + 1);
  reboundA.play(6_500, 0, 1);
  reboundA.sample(8_500, 2, 1);
  assertMs(store.getElapsedMs("A"), 6_000);

  // 组件重复挂载/重复绑定：旧绑定立即失效，不能重复累计。
  const duplicate = clockA.bindMedia();
  assert.equal(bindingA.active, false);
  assert.equal(reboundA.active, false);
  assert.equal(duplicate.active, true);
  duplicate.play(8_500, 2, 1);
  duplicate.sample(9_500, 3, 1);
  assertMs(store.getElapsedMs("A"), 7_000);
  reboundA.sample(10_500, 100, 1);
  bindingA.pause(10_500, 100, 1);
  assertMs(store.getElapsedMs("A"), 7_000, "old duplicate bindings discarded");

  // 用户关房：结束计时；旧绑定迟到回调丢弃；重新打开从零开始。
  store.closeRoom("A");
  assert.equal(store.isOpen("A"), false);
  assert.equal(clockA.getState(), "closed");
  const closedElapsed = clockA.elapsedMs();
  duplicate.sample(20_000, 200, 1);
  duplicate.play(20_000, 200, 1);
  assertMs(clockA.elapsedMs(), closedElapsed, "closed room ignores callbacks");
  const reopened = store.ensureOpen("A");
  assert.ok(reopened.openGeneration > generationA, "reopen gets a new open generation");
  assertMs(reopened.elapsedMs(), 0, "reopen starts from zero");
  duplicate.sample(30_000, 300, 1);
  assertMs(reopened.elapsedMs(), 0, "old generation cannot touch reopened room");
  const reopenedBinding = reopened.bindMedia();
  reopenedBinding.play(30_000, 0, 1);
  reopenedBinding.sample(33_000, 3, 1);
  assertMs(store.getElapsedMs("A"), 3_000);

  // 换房/移除：syncRooms 结束不再存在的房间；其它房间保留。
  store.syncRooms(["B"]);
  assert.equal(store.isOpen("A"), false);
  assert.equal(store.isOpen("B"), true);
  reopenedBinding.sample(40_000, 40, 1);
  assertMs(store.getElapsedMs("B"), 4_000, "other room unaffected by removal");

  // 离开观看页：closeAll 结束全部计时，返回后恢复同布局仍从零开始。
  store.closeAll();
  assert.equal(store.activeRoomIds().length, 0);
  assert.equal(store.isOpen("B"), false);
  bindingB.sample(50_000, 50, 1);
  assertMs(clockB.elapsedMs(), 4_000, "leave page freezes and ends old timing");
  store.syncRooms(["A", "B"]);
  assertMs(store.getElapsedMs("A"), 0);
  assertMs(store.getElapsedMs("B"), 0);
});

test("W3 implementation wiring keeps live clock on room open generation and leaves local replay untouched", () => {
  const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
  const watch = read("../src/features/watch/WatchPage.tsx");
  const player = read("../src/features/watch/Player.tsx");
  const replay = read("../src/features/media/RoomRecordingsPage.tsx");

  assert.match(watch, /new WatchClockStore\(\)/);
  assert.match(watch, /const openRoomIds = order\.filter/);
  assert.match(watch, /clockStore\.syncRooms\(openRoomIds\)/);
  assert.match(watch, /watchDiagnostics\.retainReloadIntents\(openRoomIds\)/);
  assert.match(watch, /useEffect\(\(\) => \(\) => clockStore\.closeAll\(\), \[clockStore\]\)/);
  assert.match(watch, /sawReconnectPlaceholderRef/);
  assert.match(watch, /noteReloadIntent\(roomId, "quality-change"\)/);
  assert.match(watch, /noteReloadIntent\(roomId, "line-change"\)/);
  assert.match(watch, /noteReloadIntent\(roomId, "manual-retry"\)/);
  assert.match(watch, /watchClock=\{\{/);

  assert.match(player, /clock\.bindMedia\(\)/);
  assert.match(player, /binding\.detach\(/);
  assert.match(player, /if \(!store \|\| !roomId \|\| vod\) return;/);
  assert.match(player, /visibilitychange/);
  assert.match(player, /watchdog-reload/);
  assert.match(player, /manual-reload/);
  assert.match(player, /manual-retry/);
  assert.match(player, /hls-media-recovery/);
  assert.match(player, /hls-network-recovery/);
  assert.match(player, /manifest-retry/);
  assert.match(player, /recordBind\(/);
  assert.match(player, /recordState\(/);
  assert.doesNotMatch(player, /setInterval\(\(\) => setElapsed/);
  assert.match(
    player,
    /<span className="player-controls__time" data-vod=\{vod \? "" : undefined\}>[\s\S]{0,220}vod\s*\? clock\(scrubMs \?\? positionMs\)/,
  );

  // 本地回放继续用播放位置/总时长/拖动，不传直播观看时钟。
  assert.doesNotMatch(replay, /watchClock/);
  assert.match(replay, /durationMs=\{playingDurationMs\}/);
  assert.match(replay, /seekRevision=\{seekRevision\}/);
  assert.match(replay, /onSeek=\{/);
});
