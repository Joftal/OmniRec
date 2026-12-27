/**
 * 轻量直播播放路径选择与有界回退纯逻辑（可直接在 Node 单测中导入验证）。
 *
 * 本地录像回放（vod === true）绝不进入轻量 FLV 或轻量回退分支。
 */

export type LivePlaybackMode = "light_flv" | "light_hls" | "ffmpeg_hls";

export type LightFallbackReason =
  | "light_capability_failed"
  | "light_first_frame_failed"
  | "light_decode_failed"
  | "light_stream_error";

export type LiveEngineChoice =
  | "hls"
  | "native-hls"
  | "mpegts"
  | "light_capability_failed";

export function isHevcCodecName(codec: string | null | undefined): boolean {
  if (!codec) return false;
  const lower = codec.trim().toLowerCase();
  return lower === "hevc" || lower === "h265" || lower === "h.265";
}

export function chooseLivePlaybackEngine(input: {
  vod: boolean;
  livePlaybackMode?: string | null;
  hlsJsSupported: boolean;
  preferNativeLive: boolean;
  nativeHlsSupported: boolean;
  mpegtsSupported: boolean;
  mpegtsLiveSupported: boolean;
  mpegtsH265Supported: boolean;
  codec?: string | null;
}): LiveEngineChoice {
  // 本地录像回放始终沿用原有 hls.js / 原生 HLS 路径。
  if (input.vod) {
    return input.hlsJsSupported ? "hls" : "native-hls";
  }
  if (input.livePlaybackMode === "light_flv") {
    if (!input.mpegtsSupported || !input.mpegtsLiveSupported) {
      return "light_capability_failed";
    }
    if (isHevcCodecName(input.codec) && !input.mpegtsH265Supported) {
      return "light_capability_failed";
    }
    return "mpegts";
  }
  if (input.livePlaybackMode === "light_hls") {
    if (input.hlsJsSupported && !input.preferNativeLive) return "hls";
    if (input.nativeHlsSupported) return "native-hls";
    return "light_capability_failed";
  }
  return input.hlsJsSupported && !input.preferNativeLive ? "hls" : "native-hls";
}

export type MpegtsErrorDecision = "retry" | LightFallbackReason;

/**
 * 判定 mpegts.js 错误或 <video> 解码错误的处理动作：
 * - 首帧确认前：编码/封装不支持 → light_capability_failed；格式/MSE/解码 → light_first_frame_failed；
 *   网络异常 → light_stream_error（交后端先核实真实代理/源站拒绝）。
 * - 首帧确认后：允许至多 1 次本地重建恢复解码，耗尽后回退 light_decode_failed；网络异常交后端重连。
 */
export function mpegtsErrorAction(input: {
  errorType: string;
  errorDetail: string;
  frameConfirmed: boolean;
  decodeRecoveriesUsed: number;
  videoDecodeError: boolean;
}): MpegtsErrorDecision {
  const detail = input.errorDetail ?? "";
  const type = input.errorType ?? "";
  const isUnsupported =
    detail === "MediaCodecUnsupported" || detail === "MediaFormatUnsupported";
  const isDecodeOrFormat =
    input.videoDecodeError ||
    detail === "MediaFormatError" ||
    detail === "MediaMSEError" ||
    type === "MediaError";
  const isNetwork = type === "NetworkError";

  if (!input.frameConfirmed) {
    if (isUnsupported) return "light_capability_failed";
    if (isNetwork) return "light_stream_error";
    if (isDecodeOrFormat) return "light_first_frame_failed";
    return "light_first_frame_failed";
  }
  if (isUnsupported) return "light_decode_failed";
  if (isNetwork) return "light_stream_error";
  if (isDecodeOrFormat) {
    return input.decodeRecoveriesUsed < 1 ? "retry" : "light_decode_failed";
  }
  return "light_stream_error";
}

/**
 * 仅在轻量 HLS 模式下把首帧/编解码不可恢复失败映射为后端受控回退短码；
 * 本地回放和 FFmpeg HLS 模式一律返回 null，保持原错误语义。
 */
export function hlsLightFallbackReason(input: {
  vod: boolean;
  livePlaybackMode?: string | null;
  frameConfirmed: boolean;
  isDecodeFailure: boolean;
  details?: string | null;
}): LightFallbackReason | null {
  if (input.vod || input.livePlaybackMode !== "light_hls") return null;
  if (input.isDecodeFailure) {
    return input.frameConfirmed ? "light_decode_failed" : "light_first_frame_failed";
  }
  if (
    !input.frameConfirmed &&
    (input.details === "manifestParsingError" ||
      input.details === "fragParsingError" ||
      input.details === "bufferAddCodecError" ||
      input.details === "manifestLoadTimeOut" ||
      input.details === "manifestIncompatibleCodecsError" ||
      input.details === "bufferIncompatibleCodecsError")
  ) {
    return "light_first_frame_failed";
  }
  return null;
}

/** 保证同一媒体源代次至多发送一次轻量回退反馈，防止重复 IPC 与迟到事件抖动。 */
export function createLightFallbackGuard() {
  let lastToken = -1;
  return {
    claim(sourceToken: number): boolean {
      if (sourceToken === lastToken) return false;
      lastToken = sourceToken;
      return true;
    },
    reset() {
      lastToken = -1;
    },
  };
}

/**
 * mpegts.js 在 isLive:true 时忽略 lazyLoad，且 autoCleanupSourceBuffer 只回收 currentTime 之前的后向缓冲。
 * 直播暂停超过阈值或前向缓冲达到上限时断开接收（保留末帧），恢复时重新贴近直播边缘，防止内存无限增长。
 */
export const LIVE_FLV_PAUSED_MAX_FORWARD_SEC = 20;
export const LIVE_FLV_PAUSED_MAX_MS = 15_000;

export function shouldSuspendLiveFlvPause(input: {
  paused: boolean;
  pausedMs: number;
  forwardBufferedSec: number;
}): boolean {
  if (!input.paused) return false;
  return (
    input.forwardBufferedSec >= LIVE_FLV_PAUSED_MAX_FORWARD_SEC ||
    input.pausedMs >= LIVE_FLV_PAUSED_MAX_MS
  );
}

/**
 * 长暂停销毁 mpegts.js 实例前仅从 <video> 抓取有界末帧到内存 canvas（不截控件/弹幕、不落盘）。
 * 最长边限制为 1280px（16:9 最多约 3.6 MB RGBA），失败或视频未就绪时清空画布并优雅降级。
 */
export const LIVE_FLV_PAUSED_FRAME_MAX_EDGE = 1280;

export function computeBoundedFrameSize(
  videoWidth: number,
  videoHeight: number,
  maxEdge = LIVE_FLV_PAUSED_FRAME_MAX_EDGE,
): { width: number; height: number } | null {
  if (
    !Number.isFinite(videoWidth) ||
    !Number.isFinite(videoHeight) ||
    videoWidth <= 0 ||
    videoHeight <= 0 ||
    !Number.isFinite(maxEdge) ||
    maxEdge <= 0
  ) {
    return null;
  }
  const longest = Math.max(videoWidth, videoHeight);
  const scale = longest > maxEdge ? maxEdge / longest : 1;
  return {
    width: Math.max(1, Math.round(videoWidth * scale)),
    height: Math.max(1, Math.round(videoHeight * scale)),
  };
}

export type PausedFrameVideoLike = {
  videoWidth: number;
  videoHeight: number;
  readyState?: number;
};

export type PausedFrameCanvasLike = {
  width: number;
  height: number;
  getContext: (contextId: "2d") => {
    drawImage: (image: CanvasImageSource, dx: number, dy: number, dw: number, dh: number) => void;
    clearRect?: (x: number, y: number, w: number, h: number) => void;
  } | null;
};

export function clearPausedVideoFrame(canvas: PausedFrameCanvasLike | null | undefined): void {
  if (!canvas) return;
  try {
    const ctx = canvas.width > 0 && canvas.height > 0 ? canvas.getContext("2d") : null;
    ctx?.clearRect?.(0, 0, canvas.width, canvas.height);
  } catch {
    // 忽略已回收画布清理异常。
  }
  try {
    canvas.width = 0;
    canvas.height = 0;
  } catch {
    // 忽略只读或已卸载画布属性异常。
  }
}

export function capturePausedVideoFrameInto(
  video: PausedFrameVideoLike | null | undefined,
  canvas: PausedFrameCanvasLike | null | undefined,
  maxEdge = LIVE_FLV_PAUSED_FRAME_MAX_EDGE,
): boolean {
  if (!video || !canvas) return false;
  if (typeof video.readyState === "number" && video.readyState < 2) {
    clearPausedVideoFrame(canvas);
    return false;
  }
  const size = computeBoundedFrameSize(video.videoWidth, video.videoHeight, maxEdge);
  if (!size) {
    clearPausedVideoFrame(canvas);
    return false;
  }
  try {
    canvas.width = size.width;
    canvas.height = size.height;
    const ctx = canvas.getContext("2d");
    if (!ctx) {
      clearPausedVideoFrame(canvas);
      return false;
    }
    ctx.drawImage(video as CanvasImageSource, 0, 0, size.width, size.height);
    return true;
  } catch {
    clearPausedVideoFrame(canvas);
    return false;
  }
}

/**
 * 轻量 FLV 保守长延迟追赶（仅用于播放中因解码卡顿导致的缓冲末端明显领先播放头）：
 * - 不启用 mpegts.js 内置 liveBufferLatencyChasing（无冷却、无 seeking/首帧门控，且短暂停恢复后会在首个 updateend 立刻跳帧）；
 * - 不启用 liveSync（绝不修改 playbackRate）；
 * - 单路稳态通常滞后 1–4s 不触发；仅在首帧确认、播放中、非 seeking、冷却 >= 4s 且滞后 >= 6s（短暂停恢复后 >= 基线 + 3s）时
 *   seek 至缓冲末端前 1.5s，避免持续落后或过度 seek。
 */
export const LIVE_FLV_LATENCY_MAX_SEC = 6;
export const LIVE_FLV_LATENCY_TARGET_REMAIN_SEC = 1.5;
export const LIVE_FLV_LATENCY_COOLDOWN_MS = 4_000;
export const LIVE_FLV_RESUME_LAG_MARGIN_SEC = 3;

export type LiveFlvLatencyState = {
  lastCatchUpMs: number;
  resumeLagBaselineSec: number;
};

export function createLiveFlvLatencyState(): LiveFlvLatencyState {
  return { lastCatchUpMs: -Infinity, resumeLagBaselineSec: 0 };
}

export function noteLiveFlvResumeLag(
  state: LiveFlvLatencyState,
  lagSec: number,
): LiveFlvLatencyState {
  const safeLag = Number.isFinite(lagSec) && lagSec > 0 ? lagSec : 0;
  return {
    lastCatchUpMs: state.lastCatchUpMs,
    resumeLagBaselineSec: safeLag > LIVE_FLV_LATENCY_MAX_SEC ? safeLag : 0,
  };
}

export function stepLiveFlvLatencyCatchUp(
  state: LiveFlvLatencyState,
  input: {
    nowMs: number;
    frameConfirmed: boolean;
    paused: boolean;
    seeking: boolean;
    starting: boolean;
    readyState: number;
    currentTime: number;
    bufferedStart: number;
    bufferedEnd: number;
  },
): { state: LiveFlvLatencyState; seekTo: number | null } {
  if (
    !input.frameConfirmed ||
    input.paused ||
    input.seeking ||
    input.starting ||
    input.readyState < 2 ||
    !Number.isFinite(input.currentTime) ||
    !Number.isFinite(input.bufferedStart) ||
    !Number.isFinite(input.bufferedEnd) ||
    input.bufferedEnd <= input.bufferedStart
  ) {
    return { state, seekTo: null };
  }
  const lag = input.bufferedEnd - input.currentTime;
  if (!Number.isFinite(lag)) return { state, seekTo: null };
  const nextBaseline = lag <= LIVE_FLV_LATENCY_MAX_SEC ? 0 : state.resumeLagBaselineSec;
  const threshold = Math.max(
    LIVE_FLV_LATENCY_MAX_SEC,
    nextBaseline > 0 ? nextBaseline + LIVE_FLV_RESUME_LAG_MARGIN_SEC : 0,
  );
  if (lag < threshold || input.nowMs - state.lastCatchUpMs < LIVE_FLV_LATENCY_COOLDOWN_MS) {
    return nextBaseline === state.resumeLagBaselineSec
      ? { state, seekTo: null }
      : { state: { ...state, resumeLagBaselineSec: nextBaseline }, seekTo: null };
  }
  const rawTarget = input.bufferedEnd - LIVE_FLV_LATENCY_TARGET_REMAIN_SEC;
  const target = Math.max(input.bufferedStart, Math.min(rawTarget, input.bufferedEnd - 0.5));
  if (target <= input.currentTime + 0.5 || target >= input.bufferedEnd) {
    return { state, seekTo: null };
  }
  return {
    state: { lastCatchUpMs: input.nowMs, resumeLagBaselineSec: 0 },
    seekTo: target,
  };
}
