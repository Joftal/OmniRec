/**
 * HLS 清单加载与点播起播恢复策略（供 Player 与回归单测共用）。
 *
 * hls.js 在首个清单尚未加载成功时调用 `startLoad()` 是空操作（levels 为空），
 * 必须对清单阶段错误重新调用 `loadSource(url)` 并设置有限次退避重试，
 * 避免播放器永久卡死在「缓冲中」。
 */

export const MANIFEST_RETRY_DELAYS_MS = [500, 1000, 1500] as const;

export const MANIFEST_BOOT_TIMEOUT_MS = 12_000;

const MANIFEST_ERROR_DETAILS = new Set([
  "manifestLoadError",
  "manifestLoadTimeOut",
  "manifestParsingError",
  "manifestIncompatibleCodecsError",
]);

export function isManifestStageError(manifestLoaded: boolean, details: string | undefined): boolean {
  if (!manifestLoaded) return true;
  return Boolean(details && MANIFEST_ERROR_DETAILS.has(details));
}

/** 返回第 `attempt` 次（从 1 开始）清单重试前的退避毫秒数；超出上限返回 null 表示应上报致命错误。 */
export function manifestRetryDelayMs(attempt: number): number | null {
  if (!Number.isInteger(attempt) || attempt < 1 || attempt > MANIFEST_RETRY_DELAYS_MS.length) {
    return null;
  }
  return MANIFEST_RETRY_DELAYS_MS[attempt - 1];
}

/**
 * 计算 hls.js 的 `startPosition`：
 * - 点播（VOD）：永远显式给出非负秒数（优先卡死重载前的 `resumeAtSec`，其次 `startAtSec`，最低为 0），
 *   避免渐进 `EVENT` 播放列表尚无 `#EXT-X-ENDLIST` 时 `-1` 跳到直播边缘。
 * - 直播：保持 `-1` 贴近直播边缘。
 */
export function computeInitialStartPosition(
  vod: boolean,
  startAtSec: number | undefined,
  resumeAtSec: number | null | undefined,
): number {
  if (!vod) return -1;
  if (typeof resumeAtSec === "number" && Number.isFinite(resumeAtSec) && resumeAtSec >= 0) {
    return resumeAtSec;
  }
  if (typeof startAtSec === "number" && Number.isFinite(startAtSec) && startAtSec >= 0) {
    return startAtSec;
  }
  return 0;
}

// 只有最后一个窗口真正播完才回到片头待播。暂停、拖到末尾前的最后一帧、
// 内部续窗和时间戳取整都不能单独判定整段已结束。
export function replayVariantStart(
  positionMs: number,
  paused: boolean,
  ended: boolean,
  windowEndMs: number,
  durationMs: number,
) {
  if (ended && durationMs > 0 && windowEndMs >= durationMs) {
    return { positionMs: 0, startPaused: true };
  }
  return { positionMs: Math.round(positionMs), startPaused: paused };
}

export function containsSeekTarget(ranges: TimeRanges, target: number): boolean {
  for (let index = 0; index < ranges.length; index += 1) {
    if (ranges.start(index) <= target && target <= ranges.end(index)) return true;
  }
  return false;
}

/** 原生 HLS 在元数据就绪前也可能收到点击。等目标可定位，再应用最后一次选择。 */
export function prepareNativeReplayStart(
  video: HTMLVideoElement,
  target: number,
  startPaused: boolean,
  isCurrent: () => boolean,
  play: () => void,
) {
  let pending: number | null = target;
  // 初始按钮显示“播放”，首次点击请求播放。没有点击时才沿用传入的自动续播意图。
  let requestedPlay: boolean | undefined;
  let stopWaiting: (() => void) | undefined;
  const cancel = () => {
    pending = null;
    stopWaiting?.();
    stopWaiting = undefined;
  };
  const tryStart = () => {
    if (pending === null || !isCurrent() || !containsSeekTarget(video.seekable, pending)) return;
    try {
      video.currentTime = pending;
    } catch {
      // WebKit 的范围可能刚变化，等下一次更新后再尝试。
      return;
    }
    if (pending > 0 && video.currentTime === 0) return;
    cancel();
    if (requestedPlay ?? !startPaused) play();
  };
  return {
    get pendingTarget() { return pending; },
    get paused() { return !(requestedPlay ?? !startPaused); },
    aligned: () => pending === null,
    togglePause() { requestedPlay = !requestedPlay; },
    seekTo(next: number) {
      if (pending !== null) pending = next;
    },
    waitForSeekable(clock: Window, onTimeout: () => void) {
      if (pending === null || stopWaiting || !isCurrent()) return;
      const timer = clock.setInterval(tryStart, 150);
      const deadline = clock.setTimeout(() => {
        if (pending === null) return;
        cancel();
        if (isCurrent()) onTimeout();
      }, 8_000);
      const events = ["progress", "durationchange", "loadedmetadata"] as const;
      stopWaiting = () => {
        clock.clearInterval(timer);
        clock.clearTimeout(deadline);
        for (const name of events) video.removeEventListener(name, tryStart);
      };
      for (const name of events) video.addEventListener(name, tryStart);
      tryStart();
    },
    cancel,
  };
}

/**
 * WebKit 的 MSE 在 play() 与首次非零 seek 交叠时，可能已经报 playing 且有首帧，
 * 但媒体时钟不走。让 hls.js 先完成定位，再播放。只管当前源的这一次起播。
 */
export function prepareReplayStart(
  video: HTMLVideoElement,
  target: number,
  startPaused: boolean,
  isCurrent: () => boolean,
  play: () => void,
) {
  let pending: number | null = target;
  let hasFragment = false;
  let corrected = false;
  let timer: ReturnType<typeof setTimeout> | undefined;

  // hls.js 会把窄小的音画起点差对齐到首个可解码帧。0 不能冒充非零目标。
  const aligned = () => pending === null || (
    hasFragment && (video.currentTime > 0 || pending === 0) &&
    Math.abs(video.currentTime - pending) <= 0.25
  );

  const stopWaiting = () => {
    pending = null;
    video.removeEventListener("seeked", tryStart);
    video.removeEventListener("canplay", tryStart);
  };
  const cancel = () => {
    stopWaiting();
    clearTimeout(timer);
    video.removeEventListener("playing", checkClock);
    video.removeEventListener("pause", cancel);
    video.removeEventListener("seeking", cancel);
    video.removeEventListener("pause", replay);
  };
  const replay = () => {
    cancel();
    if (isCurrent() && video.paused && !video.seeking && !video.ended && !video.error) play();
  };

  // 起播点已缓冲但首帧仍冻结时，只重启一次时钟。不能靠快进或重载制造进度。
  const checkClock = () => {
    const at = video.currentTime;
    timer = setTimeout(() => {
      cancel();
      if (!isCurrent() || video.paused || video.seeking || video.ended || video.error ||
          video.readyState < 3 || video.playbackRate <= 0 || video.currentTime !== at) return;
      const ranges = video.buffered;
      for (let i = 0; i < ranges.length; i++) {
        if (ranges.start(i) <= at && ranges.end(i) > at) {
          video.addEventListener("pause", replay, { once: true });
          video.pause();
          break;
        }
      }
    }, 750);
  };

  const tryStart = () => {
    if (pending === null || !hasFragment || !isCurrent() || video.error || video.seeking || video.readyState < 1) return;
    const at = video.currentTime;
    // 渐进 EVENT 或 MSE 重挂时，首次 seek 可能被夹回清单开头。范围可用后补定位一次。
    if (!aligned()) {
      if (!corrected && containsSeekTarget(video.seekable, pending)) {
        try {
          video.currentTime = pending;
          corrected = true;
        } catch {
          // 范围可能已变化，下一次分片或看门狗检查再试。
        }
      }
      return;
    }
    if (video.readyState < 2 && !video.ended) return;
    stopWaiting();
    // 在片尾调用 play() 会从头重播。
    if (startPaused || !video.paused || video.ended || at >= video.duration) return;
    video.addEventListener("playing", checkClock, { once: true });
    video.addEventListener("pause", cancel);
    video.addEventListener("seeking", cancel);
    play();
  };

  video.addEventListener("seeked", tryStart);
  video.addEventListener("canplay", tryStart);
  return {
    get pendingTarget() { return pending; },
    get paused() { return startPaused; },
    aligned,
    togglePause() {
      startPaused = !startPaused;
    },
    onBuffered() {
      hasFragment = true;
      tryStart();
    },
    resetMedia() {
      if (pending === null) cancel();
      hasFragment = false;
      corrected = false;
    },
    // 手动定位替代初始位置；如果已经在播放，取消检查，绝不接管用户操作。
    seekTo(next: number) {
      if (pending === null) cancel();
      else {
        pending = next;
        corrected = false;
      }
    },
    tryStart,
    cancel,
  };
}

export type PlaybackWatchdogState = {
  /** 上一次观察到的 currentTime；首片未就绪时保持 -1。 */
  lastTime: number;
  stalls: number;
  stableTicks: number;
};

export type PlaybackWatchdogSample = {
  /** 清单/元数据是否已解析成功；解析前 readyState 低属正常加载。 */
  manifestReady: boolean;
  readyState: number;
  paused: boolean;
  seeking: boolean;
  currentTime: number;
  /** startPlayback 正在等待 play() 兑现。 */
  starting: boolean;
  /** 点播为等待初始定位而暂未 play，包含丢失 seeked 或落点不正确的情形。 */
  waitingForPosition?: boolean;
  /** 调用方要求恢复暂停态（例如回放恢复），不应把首帧未就绪当成卡死。 */
  startPaused: boolean;
};

export type PlaybackWatchdogAction = "idle" | "nudge" | "reload";

export type PlaybackWatchdogStep = {
  state: PlaybackWatchdogState;
  action: PlaybackWatchdogAction;
  /** 连续稳定前进达到 5 拍，调用方可重置恢复预算。 */
  healthy: boolean;
  awaitingFirstFrame: boolean;
};

export const PLAYBACK_WATCHDOG_TICKS = {
  nudge: 2,
  reload: 6,
  heal: 5,
} as const;

/**
 * 推进一次播放看门狗：
 * - 清单解析成功后若长时间停在 readyState < 2（首片/首帧未就绪、无法进入播放），
 *   也累计卡死拍数并触发 nudge/reload，而不是只在已开始播放后才生效；
 * - 正常播放时 progress 不变累计卡死，连续 5 拍前进视为恢复健康；
 * - 普通暂停/seek 不计卡死。点播首次定位尚未完成时不能因 paused/seeking 而无限等。
 */
export function stepPlaybackWatchdog(
  prev: PlaybackWatchdogState,
  sample: PlaybackWatchdogSample,
): PlaybackWatchdogStep {
  if (sample.seeking && !sample.waitingForPosition) {
    return { state: prev, action: "idle", healthy: false, awaitingFirstFrame: false };
  }
  const awaitingFirstFrame =
    sample.manifestReady &&
    (sample.waitingForPosition ||
      (sample.readyState < 2 && !sample.startPaused && (sample.starting || !sample.paused)));
  if (awaitingFirstFrame) {
    const stalls = prev.stalls + 1;
    const action =
      stalls >= PLAYBACK_WATCHDOG_TICKS.reload
        ? "reload"
        : stalls === PLAYBACK_WATCHDOG_TICKS.nudge || stalls === PLAYBACK_WATCHDOG_TICKS.nudge * 2
          ? "nudge"
          : "idle";
    return {
      state: { lastTime: prev.lastTime, stalls, stableTicks: 0 },
      action,
      healthy: false,
      awaitingFirstFrame: true,
    };
  }
  if (sample.paused || sample.readyState < 2) {
    return { state: prev, action: "idle", healthy: false, awaitingFirstFrame: false };
  }
  if (sample.currentTime !== prev.lastTime) {
    const stableTicks = prev.stableTicks + 1;
    return {
      state: { lastTime: sample.currentTime, stalls: 0, stableTicks },
      action: "idle",
      healthy: stableTicks >= PLAYBACK_WATCHDOG_TICKS.heal,
      awaitingFirstFrame: false,
    };
  }
  const stalls = prev.stalls + 1;
  const action =
    stalls >= PLAYBACK_WATCHDOG_TICKS.reload
      ? "reload"
      : stalls === PLAYBACK_WATCHDOG_TICKS.nudge || stalls === PLAYBACK_WATCHDOG_TICKS.nudge * 2
        ? "nudge"
        : "idle";
  return {
    state: { lastTime: prev.lastTime, stalls, stableTicks: 0 },
    action,
    healthy: false,
    awaitingFirstFrame: false,
  };
}
