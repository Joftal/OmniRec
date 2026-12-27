/**
 * 播放器 306 的纯逻辑：画质/线路菜单展示、首帧确认、播放信息与解码失败判定。
 * 仅服务 Player；不读取模块外未约定字段，便于回归单测直接覆盖。
 */

export type QualityOptionLike = {
  value: number;
  label: string;
  hint?: string;
  disabled?: boolean;
};

export type QualityMenuRow = QualityOptionLike & {
  key: string;
  selected: boolean;
  auto: boolean;
};

/**
 * 画质菜单只勾用户选择；自动项由 Player 单独追加且永不重复。
 * 最高可用由调用方放进 options 末尾，这里只做去重与顺序保留。
 */
export function buildQualityMenuRows(
  options: readonly QualityOptionLike[],
  selectedValue: number,
  autoLabel: string,
): QualityMenuRow[] {
  const rows: QualityMenuRow[] = [];
  const seen = new Set<number>();
  for (const option of options ?? []) {
    if (!option || option.value === 0 || seen.has(option.value)) continue;
    seen.add(option.value);
    rows.push({
      ...option,
      key: "qn:" + option.value,
      selected: selectedValue === option.value,
      auto: false,
    });
  }
  rows.push({
    value: 0,
    label: autoLabel,
    key: "qn:auto",
    selected: selectedValue === 0,
    auto: true,
  });
  return rows;
}

export type LineOptionLike = {
  value: string | null;
  label: string;
  hint?: string;
  disabled?: boolean;
};

export type LineMenuRow = LineOptionLike & {
  key: string;
  selected: boolean;
};

export function buildLineRows(
  options: readonly LineOptionLike[],
  selectedValue: string | null,
): LineMenuRow[] {
  const rows: LineMenuRow[] = [];
  const seen = new Set<string>();
  for (const option of options ?? []) {
    if (!option) continue;
    const value = option.value ?? null;
    const key = value === null ? "line:__auto__" : "line:v:" + value;
    if (seen.has(key)) continue;
    seen.add(key);
    rows.push({
      ...option,
      value,
      key,
      selected: value === (selectedValue ?? null),
    });
  }
  return rows;
}

export type VideoFrameProbe = {
  readyState?: number;
  videoWidth?: number;
  videoHeight?: number;
};

/**
 * 首帧必须已有可呈现帧数据（HAVE_CURRENT_DATA 及以上）和解码尺寸；
 * loadedmetadata 只有元数据，不能当作首帧成功。
 */
export function hasPresentableFirstFrame(video: VideoFrameProbe | null | undefined): boolean {
  if (!video) return false;
  return (
    Number(video.readyState) >= 2 &&
    Number(video.videoWidth) > 0 &&
    Number(video.videoHeight) > 0
  );
}

export function shouldShowLowerQuality(input: {
  confirmed: boolean;
  selectedValue: number;
  relation?: string | null;
}): boolean {
  return input.confirmed && input.selectedValue !== 0 && input.relation === "lower";
}

export type QualityRelationPresentation =
  | { kind: "lower"; text: string }
  | { kind: "note"; text: string };

export function qualityRelationPresentation(input: {
  confirmed: boolean;
  selectedValue: number;
  relation?: string | null;
  reasonText?: string | null;
  differentText: string;
  higherText: string;
}): QualityRelationPresentation | null {
  if (!input.confirmed) return null;
  const relation = input.relation ?? null;
  const reason = input.reasonText?.trim() ?? "";
  if (input.selectedValue !== 0 && relation === "lower") {
    return { kind: "lower", text: reason || input.differentText };
  }
  if (relation === "higher") {
    return { kind: "note", text: reason || input.higherText };
  }
  if (input.selectedValue !== 0 && relation === "unknown") {
    return { kind: "note", text: reason || input.differentText };
  }
  return null;
}

export type PlaybackInfoRowKey =
  | "resolution"
  | "codec"
  | "format"
  | "bitrate"
  | "throughput"
  | "dropped";

export type PlaybackInfoRateKind = "bitrate" | "throughput";

export type PlaybackInfoRow = {
  key: PlaybackInfoRowKey;
  value: string;
};

/** 播放信息行：未确认或未提供的数据直接省略；标称码率与实时吞吐量分开表述。 */
export function playbackInfoRows(input: {
  confirmed: boolean;
  width: number;
  height: number;
  kbps: number;
  kbpsKind?: PlaybackInfoRateKind;
  droppedText?: string | null;
  codec?: string | null;
  format?: string | null;
}): PlaybackInfoRow[] {
  if (!input.confirmed) return [];
  const rows: PlaybackInfoRow[] = [];
  if (input.width > 0 && input.height > 0) {
    rows.push({ key: "resolution", value: `${input.width} × ${input.height}` });
  }
  const codec = input.codec?.trim();
  if (codec) rows.push({ key: "codec", value: codec });
  const format = input.format?.trim();
  if (format) rows.push({ key: "format", value: format });
  if (input.kbps > 0) {
    const rateKey: PlaybackInfoRowKey = input.kbpsKind === "throughput" ? "throughput" : "bitrate";
    rows.push({ key: rateKey, value: `${input.kbps} kbps` });
  }
  const dropped = input.droppedText?.trim();
  if (dropped) rows.push({ key: "dropped", value: dropped });
  return rows;
}

export const NATIVE_MEDIA_ERR_DECODE = 3;
export const MEDIA_DECODE_RECOVERY_LIMIT = 3;
export const MEDIA_NETWORK_RECOVERY_LIMIT = 3;
export const MEDIA_RECOVERY_DEDUPE_MS = 800;

export type NativeMediaErrorAction = "retry" | "decode-failed" | "fatal";

/** 原生视频只有确证的解码错误（MEDIA_ERR_DECODE）才重试并在耗尽后上报解码失败。 */
export function nativeMediaErrorAction(
  code: number | null | undefined,
  attemptsUsed: number,
): NativeMediaErrorAction {
  if (code !== NATIVE_MEDIA_ERR_DECODE) return "fatal";
  return attemptsUsed < MEDIA_DECODE_RECOVERY_LIMIT ? "retry" : "decode-failed";
}

/** VOD 原生解码重试前记住当前位置，避免重挂媒体元素跳回片头。 */
export function nativeRetryResumeSec(
  vod: boolean,
  currentTimeSec: number,
): number | null {
  if (!vod || !Number.isFinite(currentTimeSec) || currentTimeSec <= 0) return null;
  return currentTimeSec;
}

export const HLS_MANIFEST_INCOMPATIBLE_CODECS = "manifestIncompatibleCodecsError";
export const HLS_INCOMPATIBLE_CODEC_DETAILS = [
  HLS_MANIFEST_INCOMPATIBLE_CODECS,
  "bufferIncompatibleCodecsError",
] as const;

export type HlsDecodeEvidenceInput = {
  details?: string | null;
  videoDecodeError?: boolean;
  codecUnsupported?: boolean;
};

/**
 * 只有明确的编码不兼容、可验证编码不支持或 HTMLVideoElement 解码错误才算解码证据；
 * fragParsingError、普通追加/解析失败、缓冲/配额/未知等 details 单独不构成解码失败。
 */
export function isHlsDecodeEvidence(input: HlsDecodeEvidenceInput): boolean {
  if (input.videoDecodeError === true || input.codecUnsupported === true) return true;
  const details = input.details ?? "";
  return (HLS_INCOMPATIBLE_CODEC_DETAILS as readonly string[]).includes(details);
}

/** 网络恢复使用独立预算，不能挤占解码恢复计数。 */
export function hlsNetworkErrorAction(recoveriesUsed: number): "retry" | "fatal" {
  return recoveriesUsed < MEDIA_NETWORK_RECOVERY_LIMIT ? "retry" : "fatal";
}

export type MediaRecoverySource = "hls" | "video";

export type MediaRecoveryCycle = {
  hls: boolean;
  video: boolean;
};

export type MediaRecoveryState = {
  recoveries: number;
  decodeEvidence: boolean;
  /** 当前恢复周期内已看到的失败来源；只用于合并同一失败的 HLS + video.error 配对。 */
  cycle: MediaRecoveryCycle | null;
};

export function createMediaRecoveryState(): MediaRecoveryState {
  return { recoveries: 0, decodeEvidence: false, cycle: null };
}

/** 配对窗口到期或 hls.js 重新 attach 后清掉当前周期；恢复次数与解码证据留在整个恢复回合。 */
export function clearMediaRecoveryCycle(state: MediaRecoveryState): MediaRecoveryState {
  return state.cycle ? { ...state, cycle: null } : state;
}

export type MediaRecoveryAction = "paired" | "retry" | "decode-failed" | "fatal";

/**
 * 媒体解码恢复状态机：
 * - 同一失败先后触发 HLS fatal 与 video.error 时，后到事件来源尚未出现在本周期，合并为 paired；
 * - 同来源再次失败、或配对窗口/hls.js attach 之后的新失败，视为独立失败并继续有界恢复；
 * - 恢复次数耗尽后只有存在解码证据才返回 decode-failed，否则返回 fatal。
 */
export function observeMediaRecoveryFailure(
  state: MediaRecoveryState,
  observation: HlsDecodeEvidenceInput & { source: MediaRecoverySource },
): { action: MediaRecoveryAction; state: MediaRecoveryState } {
  const details = observation.details ?? null;
  const evidence = isHlsDecodeEvidence(observation);
  const decodeEvidence = state.decodeEvidence || evidence;
  if (details === HLS_MANIFEST_INCOMPATIBLE_CODECS) {
    return {
      action: "decode-failed",
      state: { recoveries: state.recoveries, decodeEvidence: true, cycle: null },
    };
  }
  const source = observation.source;
  if (state.cycle && !state.cycle[source]) {
    return {
      action: "paired",
      state: {
        ...state,
        decodeEvidence,
        cycle: { ...state.cycle, [source]: true },
      },
    };
  }
  if (state.recoveries >= MEDIA_DECODE_RECOVERY_LIMIT) {
    return {
      action: decodeEvidence ? "decode-failed" : "fatal",
      state: { recoveries: state.recoveries, decodeEvidence, cycle: null },
    };
  }
  return {
    action: "retry",
    state: {
      recoveries: state.recoveries + 1,
      decodeEvidence,
      cycle: {
        hls: source === "hls",
        video: source === "video",
      },
    },
  };
}

export type NativeDecodeAttemptState = {
  url: string;
  attempts: number;
  /** 上一次原生解码重试目标的重载代次；只有这次重挂保留次数上限。 */
  retryReloadKey: number | null;
};

export function createNativeDecodeAttemptState(): NativeDecodeAttemptState {
  return { url: "", attempts: 0, retryReloadKey: null };
}

/**
 * 每次媒体 effect 建立时决定原生重试预算：
 * URL 变化、未完成携带重试的普通重建、A→B→A 均清零；只有同一 URL 的解码失败重挂保留次数。
 */
export function prepareNativeDecodeAttempt(
  state: NativeDecodeAttemptState,
  url: string,
  reloadKey: number,
): NativeDecodeAttemptState {
  const resumingDecodeRetry =
    state.url === url &&
    state.retryReloadKey !== null &&
    state.retryReloadKey === reloadKey;
  if (resumingDecodeRetry) return state;
  return { url, attempts: 0, retryReloadKey: null };
}

export function scheduleNativeDecodeRetry(
  url: string,
  reloadKey: number,
  attemptsUsed: number,
): NativeDecodeAttemptState {
  return {
    url,
    attempts: attemptsUsed + 1,
    retryReloadKey: reloadKey + 1,
  };
}
