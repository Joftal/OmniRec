import {
  codecLabel,
  qualityCodecSupported,
  sourceFormatLabel,
  viewCodecSupport,
} from "../../lib/codecSupport.ts";
import {
  localizeQualityShortText,
  localizeQualityText,
  localizeUnavailableQualityHint,
  type PlatformTextRuntime,
} from "../../lib/platformText.ts";
import type { LineInfo, QualityInfo, StreamOptions, ViewSlotInfo } from "../../lib/ipc";

export const HIGHEST_QUALITY_QN = 40_000;

export type WatchTextRuntime = {
  english: boolean;
  t: (key: string, params?: Record<string, string | number>) => string;
};

export type WatchQualityOption = {
  value: number;
  label: string;
  hint?: string;
  disabled?: boolean;
};

export type WatchLineOption = {
  value: string | null;
  label: string;
  hint?: string;
  disabled?: boolean;
};

export type WatchLineDisplay = {
  value: string | null;
  options: WatchLineOption[];
  actual?: string;
  fallbackText?: string;
};

export type WatchFeedbackTarget = {
  slot: number;
  roomId: string;
  sourceGeneration: string;
  decoded: boolean;
};

function platformRuntime(runtime: WatchTextRuntime): PlatformTextRuntime {
  return {
    english: runtime.english,
    translate: (key) => runtime.t(key),
  };
}

/** 同一房间/请求档位的能力清单键；用于丢弃 A→B→A 切换中的旧请求回包。 */
export function streamOptionsKey(roomId: string, requestedQn: number): string {
  return `${roomId}\u0000${requestedQn}`;
}

/** 仅返回 undefined 时允许独立查询。房间尚未加载时也不能抢先触发媒体授权。 */
export function publishedWatchOptions(
  platform: string | undefined,
  slot: Pick<ViewSlotInfo, "status" | "url" | "sourceGeneration" | "sourceOptions">,
): StreamOptions | null | undefined {
  if (!platform) return null;
  if (platform !== "soop") return undefined;
  if (slot.status !== "playing" || !slot.url || !slot.sourceGeneration?.trim()) return null;
  return slot.sourceOptions ?? null;
}

/** 一次性递增请求序号：只有最新请求可以提交结果，切换/卸载时显式取消。 */
export class WatchRequestGate {
  private latest = 0;

  next(): number {
    this.latest += 1;
    return this.latest;
  }

  cancel(): void {
    this.latest += 1;
  }

  isCurrent(token: number): boolean {
    return token === this.latest;
  }
}

export type WatchOptionsCursor = {
  key: string;
  /** 最近一次已接续/刷新清单的真实源代次；null 表示尚未见到真实源。 */
  sourceGeneration: string | null;
  /** 当前 key 是否已在无真实源时发起过初始请求（避免空源→首个源重复取流）。 */
  initialRequested: boolean;
};

/**
 * 能力清单刷新策略：新房间/目标取一次；初始空源到首个真实源沿用初始请求；
 * 同目标新一代真实源（同档重连/换线）用 broker 缓存刷新一次；重连占位不取流。
 */
export function nextOptionsRefreshState(input: {
  previous: WatchOptionsCursor | null;
  key: string;
  sourceGeneration?: string | null;
}): { state: WatchOptionsCursor; refresh: boolean } {
  const generation = input.sourceGeneration?.trim() || null;
  const previous = input.previous;
  if (!previous || previous.key !== input.key) {
    return {
      state: {
        key: input.key,
        sourceGeneration: generation,
        initialRequested: generation === null,
      },
      refresh: true,
    };
  }
  if (generation === null) {
    return { state: previous, refresh: false };
  }
  if (previous.sourceGeneration === generation) {
    return { state: previous, refresh: false };
  }
  if (previous.sourceGeneration === null && previous.initialRequested) {
    return {
      state: { ...previous, sourceGeneration: generation },
      refresh: false,
    };
  }
  return {
    state: { ...previous, sourceGeneration: generation },
    refresh: true,
  };
}

export type WatchOptionsRequest = {
  token: number;
  key: string;
  sourceGeneration: string | null;
};

/** 旧源、旧请求代次、A→B→A 旧回包或报错都不得提交到当前源。 */
export function optionsResponseApplies(input: {
  request: WatchOptionsRequest;
  gate: WatchRequestGate;
  currentKey: string;
  currentSourceGeneration: string | null;
}): boolean {
  if (!input.gate.isCurrent(input.request.token)) return false;
  if (input.request.key !== input.currentKey) return false;
  if (
    input.request.sourceGeneration !== null &&
    input.request.sourceGeneration !== input.currentSourceGeneration
  ) {
    return false;
  }
  return true;
}

/** 当前媒体源唯一标识；没有 url 或 sourceGeneration 时不渲染/反馈播放器。 */
export function watchSourceKey(
  roomId: string,
  url: string | null | undefined,
  sourceGeneration: string | null | undefined,
): string | null {
  const generation = sourceGeneration?.trim() ?? "";
  if (!url || !generation) return null;
  return `${roomId}\u0000${url}\u0000${generation}`;
}

/** 把播放器反馈绑定到固定槽位、房间与源代次；缺少源代次时丢弃。 */
export function playbackFeedbackTarget(
  session: Pick<ViewSlotInfo, "slot" | "roomId" | "sourceGeneration">,
  decoded: boolean,
): WatchFeedbackTarget | null {
  const sourceGeneration = session.sourceGeneration?.trim() ?? "";
  if (!sourceGeneration || !session.roomId.trim()) return null;
  return { slot: session.slot, roomId: session.roomId, sourceGeneration, decoded };
}

function qualityCodecCandidates(
  quality: Pick<QualityInfo, "codec" | "codecs">,
): string[] {
  const codecs = (Array.isArray(quality.codecs) ? quality.codecs : [])
    .filter((codec): codec is string => typeof codec === "string")
    .map((codec) => codec.trim().toLowerCase())
    .filter(Boolean);
  if (codecs.length > 0) return codecs;
  const single = typeof quality.codec === "string" ? quality.codec.trim().toLowerCase() : "";
  return single ? [single] : [];
}

/** 多编码档位被判定为不支持时，优先展示本机明确不支持的编码名。 */
export function unsupportedQualityCodec(
  quality: Pick<QualityInfo, "codec" | "codecs">,
): string {
  const candidates = qualityCodecCandidates(quality);
  if (candidates.length === 0) return "";
  const support = viewCodecSupport();
  const unsupported = candidates.find((codec) => {
    if (codec === "h264") return support.h264 === false;
    if (codec === "h265") return support.h265 === false;
    if (codec === "av1") return support.av1 === false;
    return false;
  });
  return codecLabel(unsupported ?? candidates[0]);
}

/**
 * 直播画质菜单选项：平台完整档名/原因/权限/多编码能力，
 * 缺失的已保存目标保留为禁用项，并在最后显式追加「最高可用」。
 * 自动项由 Player 单独追加，这里不返回 0。
 */
export function buildWatchQualityOptions(input: {
  qualities: readonly QualityInfo[];
  requestedQn: number;
  targetLabel?: string | null;
  runtime: WatchTextRuntime;
}): WatchQualityOption[] {
  const { qualities, requestedQn, targetLabel, runtime } = input;
  const textRuntime = platformRuntime(runtime);
  const pending = runtime.t("watch.playback.qualityPending");
  const options: WatchQualityOption[] = [];
  const seen = new Set<number>();

  for (const quality of qualities) {
    if (
      !quality ||
      quality.qn === 0 ||
      quality.qn === HIGHEST_QUALITY_QN ||
      seen.has(quality.qn)
    ) {
      continue;
    }
    seen.add(quality.qn);
    const label = localizeQualityText(quality.label, textRuntime) || pending;
    const supported = qualityCodecSupported(quality, false);
    let hint: string | undefined;
    if (!quality.available) {
      const unavailableLabel =
        quality.unavailableReason === "permission"
          ? runtime.t("watch.playback.permission")
          : quality.unavailableReason === "unavailable"
            ? runtime.t("watch.playback.unavailable")
            : runtime.t("watch.qualityUnavailable");
      hint = localizeUnavailableQualityHint(
        quality.label,
        quality.hint,
        unavailableLabel,
        textRuntime,
      );
    } else if (!supported) {
      const codec = unsupportedQualityCodec(quality);
      hint = codec
        ? runtime.t("watch.playback.unsupportedCodec", { codec })
        : runtime.t("watch.qualityCodecUnsupported", {
            codec: codecLabel(qualityCodecCandidates(quality)[0] ?? ""),
          });
    } else {
      hint = localizeQualityText(quality.hint, textRuntime) || undefined;
    }
    options.push({
      value: quality.qn,
      label,
      hint,
      disabled: !quality.available || !supported,
    });
  }

  if (requestedQn !== 0 && requestedQn !== HIGHEST_QUALITY_QN && !seen.has(requestedQn)) {
    const rawTarget = targetLabel?.trim() ?? "";
    const label = rawTarget
      ? localizeQualityText(rawTarget, textRuntime) || pending
      : pending;
    options.unshift({
      value: requestedQn,
      label,
      disabled: true,
    });
  }

  options.push({
    value: HIGHEST_QUALITY_QN,
    label: runtime.t("watch.qn.40000"),
  });
  return options;
}

/** 首帧确认后展示的真实完整档名与底栏短名；只使用后端 actualLabel，不拿目标档位猜。 */
export function buildWatchActualLabels(input: {
  session: Pick<ViewSlotInfo, "actualLabel">;
  runtime: WatchTextRuntime;
}): { actual?: string; actualShort?: string } {
  const raw = input.session.actualLabel?.trim() ?? "";
  if (!raw) return {};
  const textRuntime = platformRuntime(input.runtime);
  const actual = localizeQualityText(raw, textRuntime);
  if (!actual) return {};
  const actualShort = localizeQualityShortText(raw, textRuntime) || actual;
  return { actual, actualShort };
}

/** 所选档位的完整展示名；最高可用已确认降档时优先采用后端 targetLabel 原档名。 */
export function buildWatchQualityTarget(input: {
  requestedQn: number;
  targetLabel?: string | null;
  relation?: string | null;
  qualities?: readonly QualityInfo[];
  runtime: WatchTextRuntime;
}): string | undefined {
  const { requestedQn, targetLabel, relation, qualities = [], runtime } = input;
  if (requestedQn === 0) return undefined;
  const textRuntime = platformRuntime(runtime);
  const rawBackendLabel = targetLabel?.trim() ?? "";
  if (requestedQn === HIGHEST_QUALITY_QN) {
    if (relation === "lower" && rawBackendLabel) {
      const localized = localizeQualityText(rawBackendLabel, textRuntime);
      if (localized) return localized;
    }
    return runtime.t("watch.qn.40000");
  }
  const catalogLabel =
    qualities.find((quality) => quality && quality.qn === requestedQn)?.label?.trim() ?? "";
  for (const raw of [rawBackendLabel, catalogLabel]) {
    if (!raw) continue;
    const localized = localizeQualityText(raw, textRuntime);
    if (localized) return localized;
  }
  return runtime.t("watch.playback.qualityPending");
}

/** 当前实际编码的展示短码（HEVC / H.264 / AV1），直接来自 session.actualCodec。 */
export function buildWatchActualCodec(
  session: Pick<ViewSlotInfo, "actualCodec">,
): string | undefined {
  const raw = session.actualCodec?.trim().toLowerCase() ?? "";
  if (!raw) return undefined;
  return codecLabel(raw) || raw.toUpperCase();
}

/** 当前实际封装的展示短码（FLV / HLS / TS / DASH / AUDIO）。 */
export function buildWatchActualFormat(
  session: Pick<ViewSlotInfo, "actualFormat">,
): string | undefined {
  const raw = session.actualFormat?.trim().toLowerCase() ?? "";
  if (!raw) return undefined;
  return sourceFormatLabel(raw) || undefined;
}

/** 找到所选目标在当前平台清单中的条目（最高可用降档时按后端 targetLabel 匹配原档）。 */
export function findWatchTargetQuality(
  qualities: readonly QualityInfo[],
  requestedQn: number,
  targetLabel?: string | null,
): QualityInfo | undefined {
  if (requestedQn === HIGHEST_QUALITY_QN) {
    const label = targetLabel?.trim() ?? "";
    if (!label) return undefined;
    return qualities.find((quality) => quality && quality.label.trim() === label);
  }
  return qualities.find((quality) => quality && quality.qn === requestedQn);
}

/** 把后端原因短码映射成已本地化、安全的说明；无依据时返回 undefined。 */
export function buildWatchQualityReasonText(input: {
  reason?: string | null;
  relation?: string | null;
  targetQuality?: Pick<QualityInfo, "codec" | "codecs"> | null;
  actualLineLabel?: string | null;
  runtime: WatchTextRuntime;
}): string | undefined {
  const { reason, relation, targetQuality, actualLineLabel, runtime } = input;
  if (relation === "higher") return undefined;
  switch (reason) {
    case "unsupported_codec": {
      if (!targetQuality) return undefined;
      const codec = unsupportedQualityCodec(targetQuality);
      return codec
        ? runtime.t("watch.playback.unsupportedCodec", { codec })
        : undefined;
    }
    case "unavailable":
      return runtime.t("watch.playback.unavailable");
    case "permission":
      return runtime.t("watch.playback.permission");
    case "decode_failed":
      return runtime.t("watch.playback.decodeFailed");
    case "line_fallback": {
      const line = actualLineLabel?.trim() ?? "";
      const unavailable = runtime.t("watch.playback.lineUnavailable");
      const unknownName = runtime.t("monitor.lineNameUnavailable");
      return line && line !== unavailable && line !== unknownName
        ? runtime.t("watch.playback.lineFallback", { line })
        : undefined;
    }
    default:
      return undefined;
  }
}

/**
 * 线路菜单：原始 group.name 仅作为选择值保留，展示名按顺序编号脱敏；
 * 偏好线路保留为选中值，实际线路单独给出，不互相冒充。
 */
export function buildWatchLineDisplay(input: {
  lines: readonly LineInfo[] | null | undefined;
  preferredLine?: string | null;
  actualLine?: string | null;
  qualityReason?: string | null;
  runtime: WatchTextRuntime;
}): WatchLineDisplay {
  const knownLines = input.lines ?? null;
  const runtime = input.runtime;
  const textRuntime = platformRuntime(runtime);
  const options: WatchLineOption[] = [
    { value: null, label: runtime.t("watch.lineAuto") },
  ];
  const labelByRaw = new Map<string, string>();
  let number = 0;

  for (const line of knownLines ?? []) {
    const rawName = line?.name?.trim() ?? "";
    if (!rawName || labelByRaw.has(rawName)) continue;
    number += 1;
    const label = runtime.t("watch.playback.lineNumber", { number });
    labelByRaw.set(rawName, label);
    const unavailableReason = line.unavailableReason?.trim() ?? "";
    let hint: string | undefined;
    if (unavailableReason) {
      if (unavailableReason === "unsupported_codec") {
        const rawCodec = line.codec?.trim().toLowerCase() ?? "";
        const codec = rawCodec ? codecLabel(rawCodec) : "";
        hint = codec
          ? runtime.t("watch.playback.unsupportedCodec", { codec })
          : runtime.t("watch.playback.lineUnavailable");
      } else {
        hint = runtime.t("watch.playback.lineUnavailable");
      }
    } else {
      const parts: string[] = [];
      const rawQuality = line.quality?.trim() ?? "";
      if (rawQuality && rawQuality !== "—") {
        const localized = localizeQualityText(rawQuality, textRuntime);
        if (localized) parts.push(localized);
      }
      const rawFormat = line.sourceFormat?.trim().toLowerCase() ?? "";
      if (rawFormat) {
        const format = sourceFormatLabel(rawFormat);
        if (format) parts.push(format);
      }
      const rawCodec = line.codec?.trim().toLowerCase() ?? "";
      if (rawCodec) {
        const codec = codecLabel(rawCodec);
        if (codec) parts.push(codec);
      }
      hint = parts.length > 0 ? parts.join(" · ") : undefined;
    }
    options.push({
      value: rawName,
      label,
      hint,
      disabled: Boolean(unavailableReason),
    });
  }

  const preferredRaw = input.preferredLine ?? null;
  const preferred = preferredRaw?.trim() ?? "";
  if (preferred && !labelByRaw.has(preferred)) {
    options.push({
      value: preferredRaw,
      label: runtime.t("monitor.lineNameUnavailable"),
      hint: runtime.t("watch.playback.lineUnavailable"),
      disabled: true,
    });
  }

  const actualRaw = input.actualLine?.trim() ?? "";
  const actualLabel = actualRaw ? labelByRaw.get(actualRaw) : undefined;
  const actual = actualRaw
    ? (actualLabel ?? runtime.t("monitor.lineNameUnavailable"))
    : undefined;
  const fallbackText =
    actualLabel && actualRaw && ((preferred && preferred !== actualRaw) || input.qualityReason === "line_fallback")
      ? runtime.t("watch.playback.lineFallback", { line: actualLabel })
      : undefined;

  return {
    value: preferred ? preferredRaw : null,
    options,
    actual,
    fallbackText,
  };
}
