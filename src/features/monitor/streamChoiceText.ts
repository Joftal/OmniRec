/**
 * Pure label/state helpers for the monitor quality and line selectors.
 *
 * 一档画质的展示名只信任当前房间/场次清单与本次目标快照。
 * 平台编号不能跨房间固定映射为档名：同一编号在不同场次可能改名，
 * 未取得可信名称时返回中性待确认，而不是套用静态词典或旧 qn 文案。
 */

export type StreamOptionsLoadState = "idle" | "loading" | "success" | "error" | "not-live";
export type LineLoadState = StreamOptionsLoadState;

/** 仅识别后端结构化错误码 room_not_live，不凭缓存 isLive 或本地化文案猜测。 */
export function isRoomNotLiveError(error: unknown): boolean {
  if (!error || typeof error !== "object") return false;
  return (error as { code?: unknown }).code === "room_not_live";
}

export const HIGHEST_QUALITY_QN = 40_000;

const NEUTRAL_QUALITY_NAMES = new Set([
  "画质待确认",
  "待确认",
  "未知",
  "未知画质",
  "未知档",
  "—",
  "-",
]);
const NEUTRAL_QUALITY_PREFIX = /^画质(?:\s+[^\s·（(]+)?$/;

function normalizePlatform(platform: string | null | undefined): string {
  return (platform ?? "").trim().toLowerCase();
}

/**
 * 平台展示名必须可读：拒绝空串、`#qn` 占位与“画质 hd/画质待确认”等内部中性占位；
 * 未知平台名不使用内部编号数字兜底。
 */
export function usableQualityName(value: string | null | undefined): string | null {
  const text = (value ?? "").trim();
  if (!text || text.startsWith("#")) return null;
  if (NEUTRAL_QUALITY_NAMES.has(text) || NEUTRAL_QUALITY_PREFIX.test(text)) return null;
  return text;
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
  | { kind: "label"; label: string; source: "loaded" | "target" }
  | { kind: "pending"; source: "pending" };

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
  return { kind: "pending", source: "pending" };
}

/** 菜单始终只保留一个最高可用项，加载中、失败或旧手选值都不得重复或覆盖它。 */
export function withSingleHighestQualityOption<T extends { value: string }>(
  options: readonly T[],
  highest: T,
): T[] {
  const highestValue = String(HIGHEST_QUALITY_QN);
  return options.filter((option) => option.value !== highestValue).concat(highest);
}

/** 线路估计至少有一项真实信息（档名、编码或格式）才展示，全部缺失才用能力待确认。 */
export function lineEstimateHasDetails(input: {
  labelQuality?: string | null;
  codec?: string | null;
  format?: string | null;
}): boolean {
  return Boolean(
    (input.labelQuality ?? "").trim() ||
      (input.codec ?? "").trim() ||
      (input.format ?? "").trim(),
  );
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
  | "not-live"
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
  } else if (loadState === "not-live") {
    selection = "not-live";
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
  "not-live": "monitor.lineStateNotLive",
  unconfirmed: "monitor.lineStateUnconfirmed",
  confirmed: "monitor.lineStateConfirmed",
};

/** Short user-facing label key for a line selection state. */
export function lineStateKey(kind: LineSelectionKind): string {
  return LINE_STATE_KEYS[kind];
}
