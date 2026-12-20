/**
 * Pure label/state helpers for the monitor quality and line selectors.
 *
 * The backend qn is only an internal id. Platform catalogs can rename a tier
 * per room (for example Douyin qn=250 is shown as 蓝光 by the platform menu),
 * so loaded room-scoped names win, then the active recording's target name,
 * then a platform-aware fallback table, and only then the generic qn copy.
 */

export type StreamOptionsLoadState = "idle" | "loading" | "success" | "error";
export type LineLoadState = StreamOptionsLoadState;

const HIGHEST_QUALITY_QN = 40_000;

const PLATFORM_QUALITY_NAMES: Record<string, Record<number, string>> = {
  bilibili: {
    80: "流畅",
    150: "高清",
    250: "超清",
    400: "蓝光",
    10_000: "原画",
    15_000: "2K",
    20_000: "4K",
    25_000: "原画真彩",
    30_000: "杜比",
  },
  douyu: {
    80: "流畅",
    150: "高清",
    250: "超清",
    400: "蓝光4M",
    401: "蓝光8M",
    10_000: "原画",
  },
  huya: {
    80: "流畅",
    150: "高清",
    250: "超清",
    400: "蓝光",
    10_000: "原画",
    15_000: "2K",
    15_100: "2K HDR",
    20_000: "4K",
    30_000: "4K HDR",
  },
  douyin: {
    79: "极速",
    80: "标清",
    150: "高清",
    250: "超清",
    400: "蓝光",
    10_000: "原画",
  },
};

function normalizePlatform(platform: string | null | undefined): string {
  return (platform ?? "").trim().toLowerCase();
}

/** Backend target fallback like "#250" is not a platform display name. */
export function usableQualityName(value: string | null | undefined): string | null {
  const text = (value ?? "").trim();
  if (!text || text.startsWith("#")) return null;
  return text;
}

export function platformQualityName(
  platform: string | null | undefined,
  qn: number,
): string | null {
  if (!Number.isInteger(qn) || qn <= 0 || qn === HIGHEST_QUALITY_QN) return null;
  const normalized = normalizePlatform(platform);
  const table = PLATFORM_QUALITY_NAMES[normalized];
  const known = table?.[qn];
  if (known) return known;
  // Huya encodes newer H.264 bitrate tiers as 100000 + kbps.
  if (normalized === "huya" && qn >= 100_000) {
    const kbps = qn - 100_000;
    if (kbps === 0) return "原画";
    if (kbps >= 1_000 && kbps % 1_000 === 0) return `蓝光${kbps / 1_000}M`;
  }
  return null;
}

export type ScopedQualityName = {
  roomId: string;
  platform?: string | null;
  qn: number;
  label?: string | null;
};

export type ResolveQualityLabelInput = {
  roomId: string;
  platform?: string | null;
  qn: number;
  mode: "record" | "view";
  /** Loaded platform catalog entry for the same room and qn. */
  loaded?: ScopedQualityName | null;
  /** Active recording target name; must match the same room and qn. */
  target?: ScopedQualityName | null;
};

export type QualityLabelResolution =
  | { kind: "auto"; key: "monitor.qn.0" | "watch.qn.auto"; source: "auto" }
  | { kind: "highest"; key: "monitor.qn.40000" | "watch.qn.40000"; source: "highest" }
  | { kind: "label"; label: string; source: "loaded" | "target" | "platform" }
  | { kind: "generic"; keys: string[]; source: "generic" };

function scopedQualityName(
  source: ScopedQualityName | null | undefined,
  input: ResolveQualityLabelInput,
): string | null {
  if (!source) return null;
  if (!source.roomId || source.roomId !== input.roomId) return null;
  if (source.qn !== input.qn) return null;
  const expectedPlatform = normalizePlatform(input.platform);
  const sourcePlatform = normalizePlatform(source.platform);
  if (expectedPlatform && sourcePlatform && expectedPlatform !== sourcePlatform) return null;
  return usableQualityName(source.label);
}

export function resolveQualityLabel(input: ResolveQualityLabelInput): QualityLabelResolution {
  if (input.qn === 0) {
    return {
      kind: "auto",
      key: input.mode === "record" ? "monitor.qn.0" : "watch.qn.auto",
      source: "auto",
    };
  }
  if (input.qn === HIGHEST_QUALITY_QN) {
    return {
      kind: "highest",
      key: input.mode === "record" ? "monitor.qn.40000" : "watch.qn.40000",
      source: "highest",
    };
  }
  const loadedLabel = scopedQualityName(input.loaded, input);
  if (loadedLabel) return { kind: "label", label: loadedLabel, source: "loaded" };
  const targetLabel = scopedQualityName(input.target, input);
  if (targetLabel) return { kind: "label", label: targetLabel, source: "target" };
  const platformLabel = platformQualityName(input.platform, input.qn);
  if (platformLabel) return { kind: "label", label: platformLabel, source: "platform" };
  const keys =
    input.mode === "record"
      ? [`monitor.qn.${input.qn}`]
      : [`watch.qn.${input.qn}`, `monitor.qn.${input.qn}`];
  return { kind: "generic", keys, source: "generic" };
}

export type LineLike = {
  name: string;
  lineId?: string | null;
};

export function lineChoiceValue(line: LineLike): string {
  const id = typeof line.lineId === "string" ? line.lineId.trim() : "";
  return id || line.name;
}

export function findLineChoice(
  value: string | null | undefined,
  items: ReadonlyArray<LineLike> | null | undefined,
): LineLike | null {
  const raw = (value ?? "").trim();
  if (!raw || !items || items.length === 0) return null;
  const byValue = items.find((line) => lineChoiceValue(line) === raw);
  if (byValue) return byValue;
  const byName = items.filter((line) => line.name === raw);
  return byName.length === 1 ? byName[0] : null;
}

export function resolveLineChoiceValue(
  value: string | null | undefined,
  items: ReadonlyArray<LineLike> | null | undefined,
): string {
  const raw = (value ?? "").trim();
  if (!raw) return "";
  if (!items) return raw;
  const matched = findLineChoice(raw, items);
  return matched ? lineChoiceValue(matched) : raw;
}

export type LineSelectionKind =
  | "auto"
  | "not-loaded"
  | "loading"
  | "load-failed"
  | "unconfirmed"
  | "confirmed";
export type LineChoiceState = LineSelectionKind | "alternate";

export type ResolvedLineState = {
  kind: LineChoiceState;
  selection: LineSelectionKind;
  alternate: boolean;
  matched: LineLike | null;
  savedValue: string;
};

export function resolveLineState(input: {
  savedLine?: string | null;
  loadState?: LineLoadState | null;
  lines?: ReadonlyArray<LineLike> | null;
  alternate?: boolean;
}): ResolvedLineState {
  const savedValue = (input.savedLine ?? "").trim();
  const alternate = Boolean(input.alternate);
  const loadState = input.loadState ?? "idle";
  let selection: LineSelectionKind;
  let matched: LineLike | null = null;
  if (!savedValue) {
    selection = "auto";
  } else if (loadState === "loading") {
    selection = "loading";
  } else if (loadState === "error") {
    selection = "load-failed";
  } else if (loadState === "success" && input.lines) {
    matched = findLineChoice(savedValue, input.lines);
    selection = matched ? "confirmed" : "unconfirmed";
  } else {
    selection = "not-loaded";
  }
  return {
    kind: alternate ? "alternate" : selection,
    selection,
    alternate,
    matched,
    savedValue,
  };
}

const LINE_STATE_KEYS: Record<LineSelectionKind, string> = {
  auto: "monitor.lineAuto",
  "not-loaded": "monitor.lineStateNotLoaded",
  loading: "monitor.lineStateLoading",
  "load-failed": "monitor.lineStateLoadFailed",
  unconfirmed: "monitor.lineStateUnconfirmed",
  confirmed: "monitor.lineStateConfirmed",
};

/** Short user-facing label key for a line selection state. */
export function lineStateKey(kind: LineSelectionKind): string {
  return LINE_STATE_KEYS[kind];
}
