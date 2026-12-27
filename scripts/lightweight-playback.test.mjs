import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  capturePausedVideoFrameInto,
  chooseLivePlaybackEngine,
  clearPausedVideoFrame,
  computeBoundedFrameSize,
  createLightFallbackGuard,
  createLiveFlvLatencyState,
  hlsLightFallbackReason,
  LIVE_FLV_LATENCY_COOLDOWN_MS,
  LIVE_FLV_LATENCY_MAX_SEC,
  LIVE_FLV_LATENCY_TARGET_REMAIN_SEC,
  LIVE_FLV_PAUSED_FRAME_MAX_EDGE,
  LIVE_FLV_PAUSED_MAX_FORWARD_SEC,
  LIVE_FLV_PAUSED_MAX_MS,
  LIVE_FLV_RESUME_LAG_MARGIN_SEC,
  mpegtsErrorAction,
  noteLiveFlvResumeLag,
  shouldSuspendLiveFlvPause,
  stepLiveFlvLatencyCatchUp,
} from "../src/features/watch/flvPlayback.ts";
import {
  createMpegtsLivePlayer,
  destroyMpegtsPlayer,
} from "../src/features/watch/mpegtsPlayer.ts";
import { viewCodecSupport } from "../src/lib/codecSupport.ts";

test("local replay (vod) never takes lightweight FLV or light fallback branch", () => {
  assert.equal(
    chooseLivePlaybackEngine({
      vod: true,
      livePlaybackMode: "light_flv",
      hlsJsSupported: true,
      preferNativeLive: false,
      nativeHlsSupported: true,
      mpegtsSupported: true,
      mpegtsLiveSupported: true,
      mpegtsH265Supported: true,
      codec: "h264",
    }),
    "hls",
  );
  assert.equal(
    chooseLivePlaybackEngine({
      vod: true,
      livePlaybackMode: "light_flv",
      hlsJsSupported: false,
      preferNativeLive: false,
      nativeHlsSupported: true,
      mpegtsSupported: true,
      mpegtsLiveSupported: true,
      mpegtsH265Supported: true,
      codec: "h264",
    }),
    "native-hls",
  );
  assert.equal(
    hlsLightFallbackReason({
      vod: true,
      livePlaybackMode: "light_hls",
      frameConfirmed: false,
      isDecodeFailure: true,
      details: "manifestIncompatibleCodecsError",
    }),
    null,
  );
});

test("live engine selection enforces MSE capability for FLV and HEVC", () => {
  assert.equal(
    chooseLivePlaybackEngine({
      vod: false,
      livePlaybackMode: "light_flv",
      hlsJsSupported: true,
      preferNativeLive: false,
      nativeHlsSupported: true,
      mpegtsSupported: true,
      mpegtsLiveSupported: true,
      mpegtsH265Supported: false,
      codec: "h264",
    }),
    "mpegts",
  );
  assert.equal(
    chooseLivePlaybackEngine({
      vod: false,
      livePlaybackMode: "light_flv",
      hlsJsSupported: true,
      preferNativeLive: true,
      nativeHlsSupported: true,
      mpegtsSupported: true,
      mpegtsLiveSupported: true,
      mpegtsH265Supported: false,
      codec: "HEVC",
    }),
    "light_capability_failed",
  );
  assert.equal(
    chooseLivePlaybackEngine({
      vod: false,
      livePlaybackMode: "light_flv",
      hlsJsSupported: true,
      preferNativeLive: false,
      nativeHlsSupported: true,
      mpegtsSupported: true,
      mpegtsLiveSupported: false,
      mpegtsH265Supported: true,
      codec: "h264",
    }),
    "light_capability_failed",
  );
  assert.equal(
    chooseLivePlaybackEngine({
      vod: false,
      livePlaybackMode: "light_hls",
      hlsJsSupported: false,
      preferNativeLive: true,
      nativeHlsSupported: true,
      mpegtsSupported: false,
      mpegtsLiveSupported: false,
      mpegtsH265Supported: false,
      codec: "HEVC",
    }),
    "native-hls",
  );
  assert.equal(
    chooseLivePlaybackEngine({
      vod: false,
      livePlaybackMode: "light_hls",
      hlsJsSupported: false,
      preferNativeLive: true,
      nativeHlsSupported: false,
      mpegtsSupported: false,
      mpegtsLiveSupported: false,
      mpegtsH265Supported: false,
      codec: "HEVC",
    }),
    "light_capability_failed",
  );
});

test("mpegts error actions distinguish capability, first frame, decode recovery, and network drops", () => {
  assert.equal(
    mpegtsErrorAction({
      errorType: "MediaError",
      errorDetail: "MediaCodecUnsupported",
      frameConfirmed: false,
      decodeRecoveriesUsed: 0,
      videoDecodeError: false,
    }),
    "light_capability_failed",
  );
  assert.equal(
    mpegtsErrorAction({
      errorType: "MediaError",
      errorDetail: "MediaMSEError",
      frameConfirmed: false,
      decodeRecoveriesUsed: 0,
      videoDecodeError: false,
    }),
    "light_first_frame_failed",
  );
  assert.equal(
    mpegtsErrorAction({
      errorType: "NetworkError",
      errorDetail: "HttpStatusCodeInvalid",
      frameConfirmed: false,
      decodeRecoveriesUsed: 0,
      videoDecodeError: false,
    }),
    "light_stream_error",
  );
  assert.equal(
    mpegtsErrorAction({
      errorType: "MediaError",
      errorDetail: "MediaMSEError",
      frameConfirmed: true,
      decodeRecoveriesUsed: 0,
      videoDecodeError: true,
    }),
    "retry",
  );
  assert.equal(
    mpegtsErrorAction({
      errorType: "MediaError",
      errorDetail: "MediaMSEError",
      frameConfirmed: true,
      decodeRecoveriesUsed: 1,
      videoDecodeError: true,
    }),
    "light_decode_failed",
  );
});

test("hls light fallback only applies to light_hls mode and guard deduplicates per source token", () => {
  assert.equal(
    hlsLightFallbackReason({
      vod: false,
      livePlaybackMode: "ffmpeg_hls",
      frameConfirmed: false,
      isDecodeFailure: true,
      details: "manifestIncompatibleCodecsError",
    }),
    null,
  );
  assert.equal(
    hlsLightFallbackReason({
      vod: false,
      livePlaybackMode: "light_hls",
      frameConfirmed: false,
      isDecodeFailure: false,
      details: "manifestLoadTimeOut",
    }),
    "light_first_frame_failed",
  );
  assert.equal(
    hlsLightFallbackReason({
      vod: false,
      livePlaybackMode: "light_hls",
      frameConfirmed: true,
      isDecodeFailure: true,
      details: "bufferIncompatibleCodecsError",
    }),
    "light_decode_failed",
  );
  assert.equal(
    hlsLightFallbackReason({
      vod: false,
      livePlaybackMode: "light_hls",
      frameConfirmed: true,
      isDecodeFailure: false,
      details: "fragLoadError",
    }),
    null,
  );

  const guard = createLightFallbackGuard();
  assert.equal(guard.claim(1), true);
  assert.equal(guard.claim(1), false);
  assert.equal(guard.claim(2), true);
  guard.reset();
  assert.equal(guard.claim(1), true);
});

test("viewCodecSupport works cleanly without DOM and watch copy reflects lightweight sharing", () => {
  const support = viewCodecSupport();
  assert.equal(support.h264, null);
  assert.equal(support.mseFlv, undefined);
  assert.equal(support.hlsLight, undefined);

  const zh = JSON.parse(readFileSync(new URL("../src/i18n/zh-CN.json", import.meta.url), "utf8"));
  const en = JSON.parse(readFileSync(new URL("../src/i18n/en-US.json", import.meta.url), "utf8"));
  assert.match(zh.watch.emptyBody, /共用媒体流/);
  assert.doesNotMatch(zh.watch.emptyBody, /每一路独立取流/);
  assert.match(en.watch.emptyBody, /share one upstream stream/i);
  assert.match(zh.app.ffmpegMissing, /观看回退/);
  assert.match(en.app.ffmpegMissing, /watch fallback/i);
});

test("createMpegtsLivePlayer registers listeners before attach/load and cleans partial instance on throw", () => {
  const events = [];
  const fakeEvents = { STATISTICS_INFO: "stats", ERROR: "error" };
  let capturedErrorHandler = null;
  const fakePlayer = {
    on(name, fn) {
      events.push(`on:${name}`);
      if (name === fakeEvents.ERROR) capturedErrorHandler = fn;
    },
    off(name) {
      events.push(`off:${name}`);
    },
    attachMediaElement() {
      events.push("attach");
    },
    load() {
      events.push("load");
      capturedErrorHandler?.("MediaError", "MediaFormatError");
    },
    pause() {
      events.push("pause");
    },
    unload() {
      events.push("unload");
    },
    detachMediaElement() {
      events.push("detach");
    },
    destroy() {
      events.push("destroy");
    },
  };
  const seenErrors = [];
  const fakeMpegts = {
    Events: fakeEvents,
    createPlayer() {
      events.push("create");
      return fakePlayer;
    },
  };
  createMpegtsLivePlayer(fakeMpegts, "http://127.0.0.1:9/live.flv", {}, {
    onStats() {},
    onError(type, detail) {
      seenErrors.push([type, detail]);
    },
  });
  assert.deepEqual(events, ["create", "on:stats", "on:error", "attach", "load"]);
  assert.deepEqual(seenErrors, [["MediaError", "MediaFormatError"]]);

  for (const failStep of ["attach", "load"]) {
    const trace = [];
    const throwingPlayer = {
      on(name) {
        trace.push(`on:${name}`);
      },
      off(name) {
        trace.push(`off:${name}`);
      },
      attachMediaElement() {
        trace.push("attach");
        if (failStep === "attach") throw new Error("attach boom");
      },
      load() {
        trace.push("load");
        if (failStep === "load") throw new Error("load boom");
      },
      pause() {
        trace.push("pause");
      },
      unload() {
        trace.push("unload");
      },
      detachMediaElement() {
        trace.push("detach");
      },
      destroy() {
        trace.push("destroy");
      },
    };
    assert.throws(
      () =>
        createMpegtsLivePlayer(
          { Events: fakeEvents, createPlayer: () => throwingPlayer },
          "http://127.0.0.1:9/live.flv",
          {},
          { onStats() {}, onError() {} },
        ),
      new RegExp(`${failStep} boom`),
    );
    assert.ok(trace.includes("off:stats"), failStep);
    assert.ok(trace.includes("off:error"), failStep);
    assert.ok(trace.includes("pause"), failStep);
    assert.ok(trace.includes("unload"), failStep);
    assert.ok(trace.includes("detach"), failStep);
    assert.ok(trace.includes("destroy"), failStep);
  }
});

test("long pause suspends live FLV before unbounded forward buffer growth", () => {
  assert.equal(
    shouldSuspendLiveFlvPause({ paused: false, pausedMs: 120_000, forwardBufferedSec: 300 }),
    false,
  );
  assert.equal(
    shouldSuspendLiveFlvPause({ paused: true, pausedMs: 3_000, forwardBufferedSec: 4 }),
    false,
  );
  assert.equal(
    shouldSuspendLiveFlvPause({
      paused: true,
      pausedMs: 4_000,
      forwardBufferedSec: LIVE_FLV_PAUSED_MAX_FORWARD_SEC,
    }),
    true,
  );
  assert.equal(
    shouldSuspendLiveFlvPause({
      paused: true,
      pausedMs: LIVE_FLV_PAUSED_MAX_MS,
      forwardBufferedSec: 2,
    }),
    true,
  );
  const playerSrc = readFileSync(
    new URL("../src/features/watch/Player.tsx", import.meta.url),
    "utf8",
  );
  assert.match(playerSrc, /try \{\s*player = createMpegtsLivePlayer\(/);
  assert.match(playerSrc, /shouldSuspendLiveFlvPause\(/);
  assert.match(playerSrc, /suspendedOnPause = true;[\s\S]{0,1000}destroyMpegtsPlayer\(player\)/);
  assert.doesNotMatch(playerSrc, /player\.unload\(\)/);
  assert.match(playerSrc, /if \(!vod && mpegtsSuspendedRef\.current\)/);

  // destroyMpegtsPlayer 必须先 detachMediaElement 移除 updateend 监听，再 unload 和 destroy，
  // 防止 mpegts.js 1.8.2 在 unload 置空 _loading_controller 后因异步 updateend 抛 TypeError。
  const order = [];
  let detached = false;
  let loadingController = { notifyBufferedPositionChanged() {} };
  destroyMpegtsPlayer({
    pause() {
      order.push("pause");
    },
    detachMediaElement() {
      order.push("detach");
      detached = true;
    },
    unload() {
      order.push("unload");
      loadingController = null;
      if (!detached) {
        loadingController.notifyBufferedPositionChanged();
      }
    },
    destroy() {
      order.push("destroy");
    },
  });
  assert.deepEqual(order, ["pause", "detach", "unload", "destroy"]);
});

test("bounded paused frame captures only video, clears on resume/source/unmount, and degrades gracefully", () => {
  assert.deepEqual(computeBoundedFrameSize(1920, 1080), {
    width: LIVE_FLV_PAUSED_FRAME_MAX_EDGE,
    height: 720,
  });
  assert.deepEqual(computeBoundedFrameSize(3840, 2160), {
    width: LIVE_FLV_PAUSED_FRAME_MAX_EDGE,
    height: 720,
  });
  assert.deepEqual(computeBoundedFrameSize(720, 1280), { width: 720, height: 1280 });
  assert.deepEqual(computeBoundedFrameSize(640, 360), { width: 640, height: 360 });
  assert.equal(computeBoundedFrameSize(0, 1080), null);
  assert.equal(computeBoundedFrameSize(1920, Number.NaN), null);

  // 正常 1080p 帧按比例缩放到 1280x720，只读取 <video> 对象。
  const drawn = [];
  const cleared = [];
  const mockCanvas = {
    width: 0,
    height: 0,
    getContext(kind) {
      if (kind !== "2d") return null;
      return {
        drawImage(...args) {
          drawn.push(args);
        },
        clearRect(...args) {
          cleared.push(args);
        },
      };
    },
  };
  const mockVideo = { videoWidth: 1920, videoHeight: 1080, readyState: 4 };
  assert.equal(capturePausedVideoFrameInto(mockVideo, mockCanvas), true);
  assert.equal(mockCanvas.width, 1280);
  assert.equal(mockCanvas.height, 720);
  assert.deepEqual(drawn, [[mockVideo, 0, 0, 1280, 720]]);

  clearPausedVideoFrame(mockCanvas);
  assert.deepEqual(cleared, [[0, 0, 1280, 720]]);
  assert.equal(mockCanvas.width, 0);
  assert.equal(mockCanvas.height, 0);

  // 失败与边界：readyState 不足、宽高归零、无 2d 上下文、drawImage 抛错均优雅降级并归零。
  mockCanvas.width = 100;
  mockCanvas.height = 100;
  assert.equal(
    capturePausedVideoFrameInto({ videoWidth: 1920, videoHeight: 1080, readyState: 1 }, mockCanvas),
    false,
  );
  assert.equal(mockCanvas.width, 0);
  assert.equal(mockCanvas.height, 0);

  mockCanvas.width = 100;
  mockCanvas.height = 100;
  assert.equal(
    capturePausedVideoFrameInto({ videoWidth: 0, videoHeight: 0, readyState: 4 }, mockCanvas),
    false,
  );
  assert.equal(mockCanvas.width, 0);

  const noCtxCanvas = { width: 80, height: 60, getContext: () => null };
  assert.equal(capturePausedVideoFrameInto(mockVideo, noCtxCanvas), false);
  assert.equal(noCtxCanvas.width, 0);
  assert.equal(noCtxCanvas.height, 0);

  const throwingCanvas = {
    width: 0,
    height: 0,
    getContext: () => ({
      drawImage() {
        throw new Error("SecurityError");
      },
    }),
  };
  assert.equal(capturePausedVideoFrameInto(mockVideo, throwingCanvas), false);
  assert.equal(throwingCanvas.width, 0);
  assert.equal(throwingCanvas.height, 0);

  // Player.tsx 契约：释放前抓帧、非交互层级低于弹幕、仅直播挂载、恢复/换源/卸载清帧、保活无转圈遮挡。
  const playerSrc = readFileSync(
    new URL("../src/features/watch/Player.tsx", import.meta.url),
    "utf8",
  );
  const captureIdx = playerSrc.indexOf("capturePausedVideoFrameInto(video, pausedFrameCanvasRef.current)");
  const destroyIdx = playerSrc.indexOf("destroyMpegtsPlayer(player);", captureIdx);
  assert.ok(captureIdx > 0 && destroyIdx > captureIdx, "必须在销毁实例之前抓取末帧");
  const canvasIdx = playerSrc.indexOf("data-paused-frame");
  const overlayIdx = playerSrc.indexOf("{overlay ? (");
  assert.ok(canvasIdx > 0 && overlayIdx > canvasIdx, "末帧画布必须位于弹幕与控件之下");
  assert.match(playerSrc, /\{!vod \? \(\s*<canvas\s+ref=\{pausedFrameCanvasRef\}\s+data-paused-frame\s+aria-hidden="true"\s+className=\{cx\(\s*"pointer-events-none absolute inset-0 z-\[1\] h-full w-full"/);
  assert.match(playerSrc, /stats\.width === 0 && !hasPausedFrame/);
  assert.match(playerSrc, /if \(!vod && mpegtsSuspendedRef\.current\) \{\s*clearPausedFrame\(\);/);
  assert.match(playerSrc, /const onPlay = \(\) => \{\s*pausedSinceMs = null;\s*clearPausedFrame\(\);/);
  assert.match(playerSrc, /if \(pausedFrameActiveRef\.current\) clearPausedFrame\(\);/);
  assert.match(playerSrc, /useEffect\(\(\) => \(\) => clearPausedFrame\(\), \[clearPausedFrame\]\);/);
  assert.match(playerSrc, /destroyed = true;\s*clearPausedFrame\(\);/);
});

test("conservative live FLV catch-up keeps steady state, pause, short-pause resume, and cooldown safe", () => {
  let state = createLiveFlvLatencyState();
  const base = {
    nowMs: 10_000,
    frameConfirmed: true,
    paused: false,
    seeking: false,
    starting: false,
    readyState: 4,
    currentTime: 10,
    bufferedStart: 0,
    bufferedEnd: 13.5,
  };

  // 单路稳态（滞后 3.5s < 6s）不触发追赶。
  assert.equal(stepLiveFlvLatencyCatchUp(state, base).seekTo, null);

  // 暂停、首帧未确认、seeking、starting、readyState 不足一律不追。
  for (const blocked of [
    { paused: true },
    { frameConfirmed: false },
    { seeking: true },
    { starting: true },
    { readyState: 1 },
  ]) {
    assert.equal(
      stepLiveFlvLatencyCatchUp(state, { ...base, bufferedEnd: 25, ...blocked }).seekTo,
      null,
    );
  }

  // 四屏掉帧落后 >= 6s：跳到末端前 1.5s，并在 4s 冷却期内不重复 seek。
  const first = stepLiveFlvLatencyCatchUp(state, {
    ...base,
    nowMs: 14_000,
    currentTime: 7.8,
    bufferedEnd: 14,
  });
  assert.equal(first.seekTo, 14 - LIVE_FLV_LATENCY_TARGET_REMAIN_SEC);
  state = first.state;
  assert.equal(
    stepLiveFlvLatencyCatchUp(state, {
      ...base,
      nowMs: 14_000 + LIVE_FLV_LATENCY_COOLDOWN_MS - 1,
      currentTime: 8,
      bufferedEnd: 16,
    }).seekTo,
    null,
  );
  const second = stepLiveFlvLatencyCatchUp(state, {
    ...base,
    nowMs: 14_000 + LIVE_FLV_LATENCY_COOLDOWN_MS,
    currentTime: 14.5,
    bufferedEnd: 21,
  });
  assert.equal(second.seekTo, 21 - LIVE_FLV_LATENCY_TARGET_REMAIN_SEC);

  // 模拟 Windows i5-9300H 24 秒卡顿（0.56x 解码速率）：1-2 次保守 seek 即可推进到 >= 17s（原仅 13-14s）。
  let simState = createLiveFlvLatencyState();
  let cur = 0;
  let seeks = 0;
  for (let t = 2; t <= 24; t += 2) {
    cur += 2 * 0.56;
    const step = stepLiveFlvLatencyCatchUp(simState, {
      ...base,
      nowMs: t * 1000,
      currentTime: cur,
      bufferedStart: 0,
      bufferedEnd: t,
    });
    simState = step.state;
    if (step.seekTo !== null) {
      cur = step.seekTo;
      seeks += 1;
    }
  }
  assert.ok(seeks >= 1 && seeks <= 2, `seeks=${seeks}`);
  assert.ok(cur >= 17, `24s 内应从卡顿推进至 >= 17s，实际 ${cur.toFixed(2)}s`);

  // 短暂停 7s 恢复：保留原位置不立即跳帧；只有继续落后超过基线 + 3s 时才追赶。
  let resumeState = noteLiveFlvResumeLag(createLiveFlvLatencyState(), 7);
  assert.equal(
    stepLiveFlvLatencyCatchUp(resumeState, {
      ...base,
      nowMs: 30_000,
      currentTime: 10,
      bufferedEnd: 17,
    }).seekTo,
    null,
  );
  const worsen = stepLiveFlvLatencyCatchUp(resumeState, {
    ...base,
    nowMs: 36_000,
    currentTime: 10,
    bufferedEnd: 10 + 7 + LIVE_FLV_RESUME_LAG_MARGIN_SEC,
  });
  assert.equal(worsen.seekTo, 20 - LIVE_FLV_LATENCY_TARGET_REMAIN_SEC);

  // 自然追回到 <= 6s 时清掉短暂停基线，恢复默认保守追赶。
  resumeState = noteLiveFlvResumeLag(createLiveFlvLatencyState(), 8);
  const recovered = stepLiveFlvLatencyCatchUp(resumeState, {
    ...base,
    nowMs: 40_000,
    currentTime: 15,
    bufferedEnd: 19,
  });
  assert.equal(recovered.seekTo, null);
  assert.equal(recovered.state.resumeLagBaselineSec, 0);

  // mpegts.js 配置显式禁用内置无门控 liveBufferLatencyChasing 和调速 liveSync，Player.tsx 不调 playbackRate。
  const mpegtsSrc = readFileSync(
    new URL("../src/features/watch/mpegtsPlayer.ts", import.meta.url),
    "utf8",
  );
  const playerSrc = readFileSync(
    new URL("../src/features/watch/Player.tsx", import.meta.url),
    "utf8",
  );
  assert.match(mpegtsSrc, /liveBufferLatencyChasing:\s*false/);
  assert.match(mpegtsSrc, /liveBufferLatencyChasingOnPaused:\s*false/);
  assert.match(mpegtsSrc, /liveSync:\s*false/);
  assert.match(playerSrc, /stepLiveFlvLatencyCatchUp\(/);
  assert.match(playerSrc, /noteLiveFlvResumeLag\(/);
  assert.ok(LIVE_FLV_LATENCY_MAX_SEC >= 6);
  const mpegtsBranchStart = playerSrc.indexOf('if (engine === "mpegts")');
  const mpegtsBranchEnd = playerSrc.indexOf('if (engine === "hls")', mpegtsBranchStart);
  assert.doesNotMatch(playerSrc.slice(mpegtsBranchStart, mpegtsBranchEnd), /playbackRate/);
});

function withTestGlobals(values, fn) {
  const originals = new Map();
  for (const [name, value] of Object.entries(values)) {
    originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name));
    if (value === undefined) delete globalThis[name];
    else Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
  }
  return Promise.resolve()
    .then(fn)
    .finally(() => {
      for (const [name, descriptor] of originals) {
        if (descriptor) Object.defineProperty(globalThis, name, descriptor);
        else delete globalThis[name];
      }
    });
}

function flvTag(type, ts, payload) {
  const body = [
    type, (payload.length >> 16) & 0xff, (payload.length >> 8) & 0xff, payload.length & 0xff,
    (ts >> 16) & 0xff, (ts >> 8) & 0xff, ts & 0xff, (ts >> 24) & 0xff, 0, 0, 0, ...payload,
  ];
  const n = body.length;
  return [...body, (n >> 24) & 0xff, (n >> 16) & 0xff, (n >> 8) & 0xff, n & 0xff];
}

test("deferred mpegts error teardown avoids unhandled null.emit rejections", async () => {
  const header = [0x46, 0x4c, 0x56, 0x01, 0x05, 0, 0, 0, 9, 0, 0, 0, 0];
  const sps = [0x67, 0x42, 0xc0, 0x1e, 0xd9, 0, 0xf0, 4, 0x4f, 0xcb, 0x80, 0xb5, 1, 1, 1, 0x40, 0, 0, 3, 0, 0x40, 0, 0, 0x0f, 3, 0xc5, 0x8b, 0xa8];
  const pps = [0x68, 0xcb, 0x83, 0xcb, 0x20];
  const avcc = [1, 0x42, 0xc0, 0x1e, 0xff, 0xe1, 0, sps.length, ...sps, 1, 0, pps.length, ...pps];
  const avcPlusAac = new Uint8Array([...header, ...flvTag(9, 0, [0x17, 0, 0, 0, 0, ...avcc]), ...flvTag(8, 0, [0xaf, 0, 0x11, 0x90])]);
  const twoChunks = [
    new Uint8Array([...header, ...flvTag(9, 0, [0x1d, 0, 0, 0, 0])]),
    new Uint8Array([...flvTag(9, 33, [0x1e, 0, 0, 0, 0])]),
  ];
  class FakeTarget {
    listeners = new Map();
    addEventListener(type, fn) { (this.listeners.get(type) ?? this.listeners.set(type, new Set()).get(type)).add(fn); }
    removeEventListener(type, fn) { this.listeners.get(type)?.delete(fn); }
    dispatch(type) { for (const fn of [...(this.listeners.get(type) ?? [])]) fn({}); }
  }
  const origCreate = URL.createObjectURL;
  const origRevoke = URL.revokeObjectURL;
  URL.createObjectURL = () => "blob:mock";
  URL.revokeObjectURL = () => {};
  try {
    await withTestGlobals(
      { self: globalThis, window: globalThis, document: { createElement: () => ({ canPlayType: () => "" }) }, HTMLVideoElement: class {} },
      async () => {
        const mpegts = (await import("mpegts.js")).default;
        const prev = [mpegts.LoggingControl.enableAll, mpegts.LoggingControl.enableError, mpegts.LoggingControl.enableWarn];
        mpegts.LoggingControl.enableAll = mpegts.LoggingControl.enableError = mpegts.LoggingControl.enableWarn = false;
        try {
          for (const { chunks, failVideoSb } of [
            { chunks: [avcPlusAac], failVideoSb: true },
            { chunks: twoChunks, failVideoSb: false },
          ]) {
            let ms;
            class FakeMS extends FakeTarget {
              static isTypeSupported() { return true; }
              readyState = "closed";
              constructor() { super(); ms = this; }
              addSourceBuffer(mime) {
                if (failVideoSb && mime.startsWith("video/")) throw Object.assign(new Error("unsupported"), { name: "NotSupportedError" });
                return Object.assign(new FakeTarget(), { updating: false, buffered: { length: 0, start: () => 0, end: () => 0 }, appendBuffer() {}, remove() {}, abort() {} });
              }
              removeSourceBuffer() {}
              endOfStream() { this.readyState = "ended"; }
            }
            let player = null, timer, errors = 0, destroyed = 0, stopped = false;
            const destroyOnce = () => { if (!player) return; const p = player; player = null; destroyed += 1; destroyMpegtsPlayer(p); };
            await withTestGlobals(
              {
                MediaSource: FakeMS,
                fetch: async () => {
                  let i = 0;
                  return { ok: true, status: 200, statusText: "OK", url: "http://127.0.0.1:9/live.flv", headers: { get: () => null }, body: { cancel: async () => {}, getReader: () => ({ read: async () => (i < chunks.length ? { done: false, value: chunks[i++] } : new Promise(() => {})), cancel: async () => {} }) } };
                },
              },
              async () => {
                const video = Object.assign(new FakeTarget(), { src: "", srcObject: null, readyState: 0, currentTime: 0, buffered: { length: 0, start: () => 0, end: () => 0 }, removeAttribute() {}, load() {}, pause() {}, play: async () => {} });
                try {
                  player = mpegts.createPlayer({ type: "flv", isLive: true, cors: true, withCredentials: false, url: "http://127.0.0.1:9/live.flv" }, { enableWorker: false, enableStashBuffer: false, isLive: true, lazyLoad: false, deferLoadAfterSourceOpen: true, statisticsInfoReportInterval: 1000 });
                  player.on(mpegts.Events.ERROR, () => { errors += 1; if (stopped) return; stopped = true; timer = setTimeout(() => { timer = undefined; destroyOnce(); }, 0); });
                  player.attachMediaElement(video);
                  player.load();
                  ms.readyState = "open";
                  ms.dispatch("sourceopen");
                  await new Promise((r) => setTimeout(r, 30));
                } finally {
                  clearTimeout(timer);
                  destroyOnce();
                }
              },
            );
            assert.ok(errors >= 1);
            assert.equal(destroyed, 1);
          }
        } finally {
          [mpegts.LoggingControl.enableAll, mpegts.LoggingControl.enableError, mpegts.LoggingControl.enableWarn] = prev;
        }
      },
    );
  } finally {
    URL.createObjectURL = origCreate;
    URL.revokeObjectURL = origRevoke;
  }
});

test("Player defers non-retry mpegts error teardown to a clearable macrotask", () => {
  const playerSrc = readFileSync(new URL("../src/features/watch/Player.tsx", import.meta.url), "utf8");
  const branch = playerSrc.slice(playerSrc.indexOf('if (engine === "mpegts")'), playerSrc.indexOf('if (engine === "hls")'));
  assert.match(branch, /clearTimeout\(errorTeardownTimer\)/);
  assert.match(branch, /errorTeardownTimer = window\.setTimeout\([\s\S]*?destroyMpegtsPlayer\(activePlayer\)/);
  assert.match(branch, /activePlayer = player;\s*if \(destroyed \|\| stopped/);
});

test("codecSupport matches ManagedMediaSource-only, AV1-only, and hev1-only capabilities", async () => {
  const cases = [
    { name: "MMS-only all", env: { MediaSource: undefined, ManagedMediaSource: { isTypeSupported: (m) => /avc1|hvc1|av01/.test(m) } }, expect: { h264: true, h265: true, av1: true, mseFlv: true, mseH264: true, mseH265: true, mseAv1: true, hlsLight: true }, mpegtsOk: true, mpegtsH265: true },
    { name: "MMS-only avc1 (cache refresh)", env: { MediaSource: undefined, ManagedMediaSource: { isTypeSupported: (m) => m.includes("avc1") } }, expect: { h264: true, h265: false, av1: false, mseFlv: true, mseH264: true, mseH265: false, mseAv1: false, hlsLight: true } },
    { name: "AV1-only", env: { MediaSource: { isTypeSupported: (m) => m.includes("av01") }, ManagedMediaSource: undefined }, expect: { h264: false, h265: false, av1: true, mseFlv: false, mseH264: false, mseH265: false, mseAv1: true, hlsLight: true }, mpegtsOk: false, hlsOk: true },
    { name: "hev1-only", env: { MediaSource: { isTypeSupported: (m) => m.includes("hev1") }, ManagedMediaSource: undefined }, expect: { h264: false, h265: true, av1: false, mseFlv: false, mseH264: false, mseH265: false, mseAv1: false, hlsLight: true }, mpegtsH265: false },
    { name: "hev1+avc1", env: { MediaSource: { isTypeSupported: (m) => /avc1|hev1/.test(m) }, ManagedMediaSource: undefined }, expect: { h264: true, h265: true, av1: false, mseFlv: true, mseH264: true, mseH265: false, mseAv1: false, hlsLight: true } },
  ];
  await withTestGlobals(
    { self: globalThis, window: globalThis, document: { createElement: () => ({ canPlayType: () => "" }) }, ReadableStream, fetch: async () => ({}) },
    async () => {
      const mpegts = (await import("mpegts.js")).default;
      const { default: Hls } = await import("hls.js");
      for (const c of cases) {
        await withTestGlobals(c.env, () => {
          if (c.mpegtsOk !== undefined) assert.equal(Boolean(mpegts.isSupported()), c.mpegtsOk, c.name);
          if (c.mpegtsH265 !== undefined) assert.equal(Boolean(mpegts.getFeatureList().mseH265Playback), c.mpegtsH265, c.name);
          if (c.hlsOk !== undefined) assert.equal(Hls.isSupported(), c.hlsOk, c.name);
          assert.deepEqual(viewCodecSupport(), c.expect, c.name);
        });
      }
    },
  );
});
