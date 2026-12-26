import assert from "node:assert/strict";
import test, { beforeEach } from "node:test";
import {
  computeInitialStartPosition,
  prepareNativeReplayStart,
  prepareReplayStart,
  replayVariantStart,
  stepPlaybackWatchdog,
} from "../src/features/watch/hlsRecovery.ts";

const ranges = (...pairs) => ({
  length: pairs.length,
  start: (i) => pairs[i][0],
  end: (i) => pairs[i][1],
});

beforeEach((t) => t.mock.timers.enable({ apis: ["setTimeout", "setInterval"] }));

test("主文件、源封装和烧录版互切，整段播完后从片头待播，不沿用末尾的时间戳", () => {
  for (const lastFrame of [5900, 6000, 6036.757]) {
    const next = replayVariantStart(lastFrame, true, true, 6037, 6037);
    assert.deepEqual(next, { positionMs: 0, startPaused: true });
    assert.equal(computeInitialStartPosition(true, next.positionMs / 1000, null), 0);
  }
  assert.deepEqual(replayVariantStart(599970, false, true, 600000, 600000), { positionMs: 0, startPaused: true });
});

test("切版本保持播放意图，普通暂停、近片尾位置和内部窗口结束不回零", () => {
  for (const paused of [true, false]) {
    for (const position of [0, 1872.6, 5999.8, 6000]) {
      assert.deepEqual(replayVariantStart(position, paused, false, 6000, 6000),
        { positionMs: Math.round(position), startPaused: paused });
    }
    assert.deepEqual(replayVariantStart(180000, paused, true, 180000, 360000),
      { positionMs: 180000, startPaused: paused });
  }
});

function nativeFixture(t, startPaused = false) {
  const actions = [];
  const video = Object.assign(new EventTarget(), {
    currentTime: 0,
    seekable: ranges([0, 2], [39, 48.6]),
  });
  let current = true;
  const start = prepareNativeReplayStart(video, 37.813, startPaused, () => current,
    () => actions.push(["play", video.currentTime]));
  const loaded = () => start.waitForSeekable(globalThis, () => actions.push(["timeout"]));
  const ready = () => {
    video.seekable = ranges([0, 48.6]);
    for (const name of ["progress", "durationchange", "loadedmetadata"]) video.dispatchEvent(new Event(name));
  };
  t.after(start.cancel);
  return { start, actions, video, loaded, ready, replace: () => { current = false; } };
}

test("原生非零回放等待期间先点播放再点暂停，目标可定位时只恢复画面", (t) => {
  const { start, video, actions, loaded, ready } = nativeFixture(t);
  loaded();
  t.mock.timers.tick(3_700);
  start.togglePause();
  assert.equal(start.paused, false);
  t.mock.timers.tick(700);
  start.togglePause();
  assert.equal(start.paused, true);
  assert.equal(video.currentTime, 0);
  assert.deepEqual(actions, []);
  t.mock.timers.tick(599);
  ready();
  assert.equal(video.currentTime, 37.813);
  assert.equal(start.pendingTarget, null);
  ready();
  t.mock.timers.tick(9_000);
  assert.deepEqual(actions, []);
});

test("原生回放未操作沿用暂停意图，初始播放按钮首次点击只请求在目标播放", (t) => {
  for (const paused of [true, false]) {
    for (const clicks of [0, 1, 2, 3]) {
      const f = nativeFixture(t, paused);
      // 首次点击也可早于 loadedmetadata。
      for (let i = 0; i < clicks; i++) f.start.togglePause();
      f.loaded();
      t.mock.timers.tick(7_999);
      assert.deepEqual(f.actions, []);
      f.ready();
      t.mock.timers.tick(1);
      const shouldPlay = clicks === 0 ? !paused : clicks % 2 === 1;
      assert.equal(f.video.currentTime, 37.813);
      assert.deepEqual(f.actions, shouldPlay ? [["play", 37.813]] : []);
    }
  }
});

test("原生回放 8 秒仍不可定位时只报错一次，卸载、切源和迟到事件不误播", (t) => {
  for (const mode of ["timeout", "unmount", "replace"]) {
    const f = nativeFixture(t);
    f.loaded();
    f.start.togglePause();
    t.mock.timers.tick(7_999);
    assert.deepEqual(f.actions, []);
    if (mode === "unmount") f.start.cancel();
    if (mode === "replace") f.replace();
    t.mock.timers.tick(1);
    const expected = mode === "timeout" ? [["timeout"]] : [];
    assert.deepEqual(f.actions, expected);
    f.ready();
    f.loaded();
    t.mock.timers.tick(12_000);
    assert.equal(f.video.currentTime, 0);
    assert.deepEqual(f.actions, expected);
  }
});

test("原生回放首次定位被夹回零时等待轮询重试，播放只在目标位置发生", (t) => {
  const f = nativeFixture(t);
  let position = 0, attempts = 0;
  Object.defineProperty(f.video, "currentTime", {
    get: () => position,
    set: (next) => { if (++attempts > 1) position = next; },
  });
  f.loaded();
  f.video.seekable = ranges([0, 48.6]);
  t.mock.timers.tick(150);
  assert.deepEqual(f.actions, []);
  t.mock.timers.tick(150);
  assert.deepEqual(f.actions, [["play", 37.813]]);
});

// 对应 Mac 上的 48.6s MP4，首片落在 36 至 38s。媒体事件与 HLS 回调可分开推进，
// 以便模拟首帧上报后 currentTime 仍然冻结，以及迟到的旧源事件。
function fixture(t, { target = 37.813, paused = false } = {}) {
  const actions = [];
  const video = Object.assign(new EventTarget(), {
    currentTime: 0, duration: 48.601, paused: true, seeking: false, ended: false,
    error: null, readyState: 0, playbackRate: 1, seekable: ranges(), buffered: ranges(),
    pause() {
      actions.push(["pause", this.currentTime]);
      this.paused = true;
    },
  });
  const emit = (name) => video.dispatchEvent(new Event(name));
  let current = true;
  const start = prepareReplayStart(video, target, paused, () => current, () => {
    actions.push(["play", video.currentTime]);
    video.paused = false;
  });
  const buffer = () => {
    video.seekable = ranges([0, 48.601]);
    video.buffered = ranges([36.067, 48.601]);
    video.readyState = 4;
    start.onBuffered();
  };
  const aligned = () => {
    video.currentTime = target;
    video.seeking = true;
    buffer();
    video.seeking = false;
    emit("seeked");
    if (!video.paused) emit("playing");
  };
  t.after(start.cancel);
  return { start, actions, video, emit, buffer, aligned, replace: () => { current = false; } };
}

test("非零起播等本源分片与定位完成，准确播放一次，正常前进不重启", (t) => {
  const { start, actions, video, emit, buffer } = fixture(t);
  video.currentTime = 37.813;
  video.readyState = 4;
  emit("canplay"); // 旧源的迟到事件
  assert.deepEqual(actions, []);
  video.seeking = true;
  buffer();
  emit("canplay");
  assert.deepEqual(actions, []);
  video.seeking = false;
  emit("seeked");
  emit("canplay");
  start.onBuffered();
  assert.equal(start.pendingTarget, null);
  emit("playing");
  video.currentTime += 0.25;
  t.mock.timers.tick(2_000);
  assert.deepEqual(actions, [["play", 37.813]]);
});

test("目标片段有数据、playing 后时钟不走，仅原位暂停再播放一次，不改媒体时间", (t) => {
  const { actions, video, emit, aligned } = fixture(t);
  aligned();
  t.mock.timers.tick(500);
  assert.deepEqual(actions, [["play", 37.813]]);
  t.mock.timers.tick(500);
  assert.equal(video.paused, true);
  emit("pause");
  emit("playing");
  t.mock.timers.tick(15_000);
  assert.deepEqual(actions, [["play", 37.813], ["pause", 37.813], ["play", 37.813]]);
  assert.equal(video.currentTime, 37.813);
});

test("原先暂停时只恢复画面，首次定位完成前用户也能取消自动播放", (t) => {
  for (const paused of [false, true]) {
    const { actions, video, start, aligned } = fixture(t, { paused });
    if (!paused) start.togglePause();
    aligned();
    t.mock.timers.tick(14_000);
    assert.equal(video.currentTime, 37.813);
    assert.equal(video.paused, true);
    assert.equal(start.pendingTarget, null);
    assert.deepEqual(actions, []);
  }
});

test("用户暂停、拖动、换源、故障、缓冲缺口、片尾均不能触发自动重启", (t) => {
  for (const change of [
    ({ video, emit }) => { video.paused = true; emit("pause"); },
    ({ start }) => start.seekTo(24),
    ({ emit }) => emit("seeking"),
    ({ replace }) => replace(),
    ({ video }) => { video.error = { code: 3 }; },
    ({ video }) => { video.buffered = ranges([30, 37.8], [38, 48.601]); },
    ({ video }) => { video.readyState = 2; },
    ({ video }) => { video.ended = true; },
    ({ start }) => start.cancel(),
  ]) {
    const f = fixture(t);
    f.aligned();
    change(f);
    t.mock.timers.tick(1_000);
    assert.deepEqual(f.actions, [["play", 37.813]]);
  }
});

test("内部 pause 回调晚于切源或用户操作，不能再调用 play", (t) => {
  for (const interrupt of [({ replace }) => replace(), ({ start }) => start.cancel()]) {
    const f = fixture(t);
    f.aligned();
    t.mock.timers.tick(1_000);
    interrupt(f);
    f.emit("pause");
    assert.deepEqual(f.actions, [["play", 37.813], ["pause", 37.813]]);
  }
});

test("渐进清单未覆盖目标不从头播放，可定位后补 seek，漏发 seeked 由复查接续", (t) => {
  const { video, start, actions, buffer } = fixture(t);
  video.readyState = 4;
  video.seekable = ranges([0, 2]);
  start.onBuffered();
  assert.equal(video.currentTime, 0);
  assert.deepEqual(actions, []);
  buffer();
  assert.equal(video.currentTime, 37.813);
  assert.deepEqual(actions, []);
  start.tryStart();
  assert.deepEqual(actions, [["play", 37.813]]);
});

test("解码重挂后重新等待本源分片，旧 seeked 不触发播放，错误落点只纠正一次", (t) => {
  const { video, start, actions, buffer, emit } = fixture(t);
  buffer();
  assert.equal(video.currentTime, 37.813);
  start.resetMedia();
  emit("seeked");
  assert.equal(start.aligned(), false);
  video.currentTime = 0;
  buffer();
  assert.equal(video.currentTime, 37.813);
  video.currentTime = 1;
  emit("canplay");
  assert.equal(start.aligned(), false);
  assert.equal(video.currentTime, 1);
  assert.deepEqual(actions, []);
  video.currentTime = 37.813;
  emit("seeked");
  assert.deepEqual(actions, [["play", 37.813]]);
});

test("目标后只有很短的尾片时仍准确起播，播放结束后不触发恢复", (t) => {
  const { video, start, actions, aligned } = fixture(t, { target: 48.55 });
  aligned();
  assert.equal(start.pendingTarget, null);
  video.currentTime = video.duration;
  video.ended = true;
  video.paused = true;
  t.mock.timers.tick(1_000);
  assert.deepEqual(actions, [["play", 48.55]]);
});

test("等待定位期间拖动以用户最新位置为准，停在实际片尾不能触发回到 0 秒", (t) => {
  const f = fixture(t);
  f.start.seekTo(12.345);
  f.video.currentTime = 37.813;
  f.buffer();
  assert.equal(f.video.currentTime, 12.345);
  f.video.buffered = ranges([12, 16]);
  f.emit("seeked");
  assert.deepEqual(f.actions, [["play", 12.345]]);
  const tail = fixture(t, { target: 48.601 });
  tail.aligned();
  assert.equal(tail.start.pendingTarget, null);
  assert.deepEqual(tail.actions, []);
});

test("初始定位丢失、错位、seeking 不结束均有界重试，日常暂停与手动定位不受影响", () => {
  for (const seeking of [false, true]) {
    const sample = {
      manifestReady: true, readyState: 4, paused: true, seeking, currentTime: 0,
      starting: false, startPaused: false, waitingForPosition: true,
    };
    let state = { lastTime: -1, stalls: 0, stableTicks: 0 };
    const actions = [];
    for (let tick = 0; tick < 6; tick++) {
      const next = stepPlaybackWatchdog(state, sample);
      state = next.state;
      actions.push(next.action);
    }
    assert.deepEqual(actions, ["idle", "nudge", "idle", "nudge", "idle", "reload"]);
    assert.equal(stepPlaybackWatchdog(state, { ...sample, waitingForPosition: false }).action, "idle");
  }
  assert.equal(computeInitialStartPosition(true, 10, 37.813), 37.813);
  assert.equal(computeInitialStartPosition(true, 0, null), 0);
  assert.equal(computeInitialStartPosition(false, 0, 37.813), -1);
});
