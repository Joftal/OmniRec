/**
 * HLS 清单加载与点播起播恢复策略（纯逻辑模块，供 Player 与回归单测共用）。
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
 * - 暂停/seek/正常加载阶段不计卡死。
 */
export function stepPlaybackWatchdog(
  prev: PlaybackWatchdogState,
  sample: PlaybackWatchdogSample,
): PlaybackWatchdogStep {
  if (sample.seeking) {
    return { state: prev, action: "idle", healthy: false, awaitingFirstFrame: false };
  }
  const awaitingFirstFrame =
    sample.manifestReady &&
    sample.readyState < 2 &&
    !sample.startPaused &&
    (sample.starting || !sample.paused);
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
