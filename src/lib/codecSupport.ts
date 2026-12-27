import type { QualityInfo } from "./bindings/QualityInfo";
import type { ViewCodecSupport } from "./bindings/ViewCodecSupport";

type ViewCodecKey = "h264" | "h265" | "av1";

const VIEW_CODEC_KEYS: readonly ViewCodecKey[] = ["h264", "h265", "av1"];

/** MSE 与原生 HLS 共用同一组编码探测类型串。 */
const VIEW_CODEC_TYPES: Record<ViewCodecKey, readonly string[]> = {
  h264: ['video/mp4; codecs="avc1.42E01E"', 'video/mp4; codecs="avc1.64001F"'],
  h265: ['video/mp4; codecs="hvc1.1.6.L123.B0"', 'video/mp4; codecs="hev1.1.6.L123.B0"'],
  av1: ['video/mp4; codecs="av01.0.05M.08"'],
};

function normalizeViewCodec(codec: string | null | undefined): ViewCodecKey | null {
  if (typeof codec !== "string") return null;
  const normalized = codec.trim().toLowerCase();
  if (normalized === "h264" || normalized === "h.264") return "h264";
  if (normalized === "h265" || normalized === "h.265" || normalized === "hevc") return "h265";
  if (normalized === "av1") return "av1";
  return null;
}

type ProbeEnvironment = {
  mse: unknown;
  mseIsTypeSupported: unknown;
  document: unknown;
  createElement: unknown;
};

type ProbeCache = {
  environment: ProbeEnvironment;
  mse: Partial<Record<ViewCodecKey, boolean>>;
  mseHvc1?: boolean;
  nativeHls: Partial<Record<ViewCodecKey, boolean>>;
  nativeManifest: boolean | null | undefined;
};

type CodecPath = {
  mse: boolean | null;
  nativeHls: boolean | null;
};

type NativeHlsProbe = {
  manifest: boolean | null;
  canPlayType: ((mime: string) => string) | null;
};

let probeCache: ProbeCache | null = null;

function currentProbeEnvironment(): ProbeEnvironment {
  const standardMse = typeof MediaSource !== "undefined" ? MediaSource : null;
  const managedMse =
    typeof (globalThis as { ManagedMediaSource?: unknown }).ManagedMediaSource !== "undefined"
      ? (globalThis as { ManagedMediaSource?: unknown }).ManagedMediaSource
      : null;
  // 与 mpegts.js 1.8.2 及 hls.js 1.7.4 一致：无 w3c MediaSource 时回退探测 ManagedMediaSource。
  const mse = standardMse ?? managedMse;
  const mseIsTypeSupported =
    mse && typeof (mse as { isTypeSupported?: unknown }).isTypeSupported === "function"
      ? (mse as { isTypeSupported: unknown }).isTypeSupported
      : null;
  const doc = typeof document !== "undefined" ? document : null;
  const createElement =
    doc && typeof (doc as { createElement?: unknown }).createElement === "function"
      ? (doc as { createElement: unknown }).createElement
      : null;
  return { mse, mseIsTypeSupported, document: doc, createElement };
}

function sameProbeEnvironment(left: ProbeEnvironment, right: ProbeEnvironment): boolean {
  return (
    left.mse === right.mse &&
    left.mseIsTypeSupported === right.mseIsTypeSupported &&
    left.document === right.document &&
    left.createElement === right.createElement
  );
}

function hasDomProbe(environment: ProbeEnvironment): boolean {
  return environment.document !== null && environment.createElement !== null;
}

function probeMseTypes(environment: ProbeEnvironment, types: readonly string[]): boolean | null {
  const mse = environment.mse as { isTypeSupported?: (type: string) => boolean } | null;
  if (!mse) return hasDomProbe(environment) ? false : null;
  if (typeof mse.isTypeSupported !== "function") return null;
  try {
    return types.some((type) => mse.isTypeSupported!(type));
  } catch {
    return null;
  }
}

function probeMse(environment: ProbeEnvironment, codec: ViewCodecKey): boolean | null {
  return probeMseTypes(environment, VIEW_CODEC_TYPES[codec]);
}

function createNativeHlsProbe(environment: ProbeEnvironment): NativeHlsProbe {
  if (!hasDomProbe(environment)) return { manifest: false, canPlayType: null };
  try {
    const video = (environment.document as Document).createElement("video") as unknown as
      | { canPlayType?: unknown }
      | null;
    if (!video || typeof video.canPlayType !== "function") {
      return { manifest: null, canPlayType: null };
    }
    const canPlayType = (video.canPlayType as (mime: string) => string).bind(video);
    const manifest = Boolean(canPlayType("application/vnd.apple.mpegurl"));
    return { manifest, canPlayType };
  } catch {
    return { manifest: null, canPlayType: null };
  }
}

function probeNativeHls(
  probe: NativeHlsProbe,
  environment: ProbeEnvironment,
  codec: ViewCodecKey,
): boolean | null {
  if (!hasDomProbe(environment)) return false;
  if (!probe.canPlayType) return null;
  if (!probe.manifest) return false;
  try {
    return VIEW_CODEC_TYPES[codec].some((type) => Boolean(probe.canPlayType!(type)));
  } catch {
    return null;
  }
}

function detectCodecPaths(): {
  paths: Record<ViewCodecKey, CodecPath>;
  mseHvc1: boolean | null;
  nativeManifest: boolean | null;
} {
  const environment = currentProbeEnvironment();
  if (!probeCache || !sameProbeEnvironment(probeCache.environment, environment)) {
    probeCache = { environment, mse: {}, nativeHls: {}, nativeManifest: undefined };
  }
  const cache = probeCache;
  let nativeProbe: NativeHlsProbe | null = null;
  const getNativeProbe = () => {
    if (!nativeProbe) {
      nativeProbe = createNativeHlsProbe(environment);
      if (nativeProbe.manifest !== null) cache.nativeManifest = nativeProbe.manifest;
    }
    return nativeProbe;
  };
  const result = {} as Record<ViewCodecKey, CodecPath>;
  for (const codec of VIEW_CODEC_KEYS) {
    let mse: boolean | null = cache.mse[codec] ?? null;
    if (mse === null) {
      const probed = probeMse(environment, codec);
      mse = probed;
      if (probed !== null) {
        cache.mse[codec] = probed;
      }
    }
    let nativeHls: boolean | null;
    if (mse === true) {
      nativeHls = null;
    } else {
      const cached = cache.nativeHls[codec];
      if (cached !== undefined) {
        nativeHls = cached;
      } else {
        const probed = probeNativeHls(getNativeProbe(), environment, codec);
        if (probed !== null) {
          cache.nativeHls[codec] = probed;
          nativeHls = probed;
        } else {
          nativeHls = null;
        }
      }
    }
    result[codec] = { mse, nativeHls };
  }
  // mpegts.js 1.8.2 的 FLV 解复用/封装与能力检查仅支持 hvc1，不支持 hev1。
  let mseHvc1: boolean | null;
  if (cache.mseHvc1 !== undefined) {
    mseHvc1 = cache.mseHvc1;
  } else if (result.h265.mse === false) {
    mseHvc1 = false;
    cache.mseHvc1 = false;
  } else {
    mseHvc1 = probeMseTypes(environment, [VIEW_CODEC_TYPES.h265[0]]);
    if (mseHvc1 !== null) cache.mseHvc1 = mseHvc1;
  }
  let nativeManifest: boolean | null;
  if (cache.nativeManifest !== undefined) {
    nativeManifest = cache.nativeManifest;
  } else if (!hasDomProbe(environment)) {
    nativeManifest = false;
  } else if (
    result.h264.mse === true ||
    result.h265.mse === true ||
    result.h264.nativeHls === true ||
    result.h265.nativeHls === true
  ) {
    nativeManifest = null;
  } else {
    nativeManifest = getNativeProbe().manifest;
  }
  return { paths: result, mseHvc1, nativeManifest };
}

function combineCodecPaths(path: CodecPath): boolean | null {
  if (path.mse === true || path.nativeHls === true) return true;
  if (path.mse === false && path.nativeHls === false) return false;
  return null;
}

function probeMseFlv(
  environment: ProbeEnvironment,
  paths: Record<ViewCodecKey, CodecPath>,
  mseHvc1: boolean | null,
): boolean | undefined {
  if (!hasDomProbe(environment)) return undefined;
  const hasStreamIo =
    typeof ReadableStream !== "undefined" && typeof fetch === "function";
  if (!environment.mse || !hasStreamIo) return false;
  return paths.h264.mse === true || mseHvc1 === true;
}

function probeHlsLight(
  environment: ProbeEnvironment,
  paths: Record<ViewCodecKey, CodecPath>,
  nativeManifest: boolean | null,
): boolean | undefined {
  if (!hasDomProbe(environment)) return undefined;
  // hls.js 1.7.4 isSupported() 显式包含 av01，AV1-only 环境下轻量 HLS 可用。
  if (paths.h264.mse === true || paths.h265.mse === true || paths.av1.mse === true) return true;
  if (paths.h264.nativeHls === true || paths.h265.nativeHls === true) return true;
  return Boolean(nativeManifest);
}

/** 当前观看 WebView 的编码能力：覆盖 MSE 与原生 HLS，null 表示未知而非明确不支持。 */
export function viewCodecSupport(): ViewCodecSupport {
  const environment = currentProbeEnvironment();
  const { paths, mseHvc1, nativeManifest } = detectCodecPaths();
  const support: ViewCodecSupport = {
    h264: combineCodecPaths(paths.h264),
    h265: combineCodecPaths(paths.h265),
    av1: combineCodecPaths(paths.av1),
  };
  const mseFlv = probeMseFlv(environment, paths, mseHvc1);
  if (mseFlv !== undefined) {
    support.mseFlv = mseFlv;
    if (paths.h264.mse !== null) support.mseH264 = paths.h264.mse;
    if (mseHvc1 !== null) support.mseH265 = mseHvc1;
    if (paths.av1.mse !== null) support.mseAv1 = paths.av1.mse;
  }
  const hlsLight = probeHlsLight(environment, paths, nativeManifest);
  if (hlsLight !== undefined) {
    support.hlsLight = hlsLight;
  }
  return support;
}

/**
 * 实际播放路径选择：仅当该编码 MSE 明确不支持且原生 HLS 明确支持时优先原生 HLS。
 * 接受 HEVC / h265 / H.265、H.264 / h264、AV1 / av1。
 */
export function preferNativeHls(codec: string | null | undefined): boolean {
  const normalized = normalizeViewCodec(codec);
  if (!normalized) return false;
  const path = detectCodecPaths().paths[normalized];
  return path.mse === false && path.nativeHls === true;
}

/** 录制链路（ffmpeg 分片 + 后处理）目前只支持 H.264/H.265；AV1 取流会生成空文件。 */
export function recordingCodecSupported(codec: string | null | undefined): boolean {
  return codec !== "av1";
}

/**
 * 旧观看接口：复用同一套能力探测与缓存，未知编码按兼容处理。
 * 真实 WebView 有 DOM 时与新判断完全一致；无 DOM 的旧测试环境保留历史兼容语义。
 */
export function videoCodecSupported(codec: string | null | undefined): boolean {
  if (!codec) return true;
  const normalized = normalizeViewCodec(codec);
  if (!normalized) return true;
  const environment = currentProbeEnvironment();
  const support = viewCodecSupport();
  if (hasDomProbe(environment)) return support[normalized] !== false;
  if (normalized === "h264") return true;
  return support[normalized] === true;
}

function qualityCodecs(quality: Pick<QualityInfo, "codec" | "codecs">): string[] {
  const values = Array.isArray(quality.codecs) ? quality.codecs : [];
  const normalized = values
    .filter((codec): codec is string => typeof codec === "string")
    .map((codec) => codec.trim().toLowerCase())
    .filter(Boolean);
  if (normalized.length > 0) return normalized;
  const single = typeof quality.codec === "string" ? quality.codec.trim().toLowerCase() : "";
  return single ? [single] : [];
}

/**
 * 一档画质是否有可播放编码：观看按当前设备能力判断，只有本档全部编码都明确不支持时才禁用；
 * 录制只看录制链路支持的编码，不受观看设备影响。
 */
export function qualityCodecSupported(
  quality: Pick<QualityInfo, "codec" | "codecs">,
  recording = false,
): boolean {
  const codecs = qualityCodecs(quality);
  if (codecs.length === 0) return true;
  if (recording) return codecs.some((codec) => recordingCodecSupported(codec));
  const support = viewCodecSupport();
  return codecs.some((codec) => {
    const normalized = normalizeViewCodec(codec);
    return normalized === null || support[normalized] !== false;
  });
}

export function codecLabel(codec: string | null | undefined): string {
  if (codec === "h265") return "HEVC";
  if (codec === "av1") return "AV1";
  if (codec === "h264") return "H.264";
  return codec ? codec.toUpperCase() : "";
}

/** 录制菜单与实际编码展示使用 H.264 / H.265 的直白写法。 */
export function recordingCodecLabel(codec: string | null | undefined): string {
  if (codec === "h264") return "H.264";
  if (codec === "h265") return "H.265";
  if (codec === "av1") return "AV1";
  return codec ? codec.toUpperCase() : "";
}

/** 源流格式短码（与成片扩展名无关）。 */
export function sourceFormatLabel(format: string | null | undefined): string {
  if (format === "flv") return "FLV";
  if (format === "hls") return "HLS";
  if (format === "ts") return "TS";
  if (format === "dash") return "DASH";
  if (format === "audio") return "AUDIO";
  return format ? format.toUpperCase() : "";
}
