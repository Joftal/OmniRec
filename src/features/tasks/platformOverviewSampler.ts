import type { PlatformHealth } from "../../lib/bindings/PlatformHealth";

/** 近一小时趋势窗口；只保留任务页可见期间的真实快照采样。 */
export const TREND_WINDOW_MS = 60 * 60 * 1000;
/** 约 2 秒一份快照，一小时 1800 份封顶，避免内存无界增长。 */
export const TREND_MAX_SAMPLES = 1800;
/** 相邻观测间隔超过它时视为断档：折线断开，不补零也不补线。 */
export const TREND_GAP_MS = 15_000;

export type TrendSample = { at: number; value: number; breakBefore?: boolean };
export type TrendPoint = { at: number; value: number };

export type TrendView = {
  /** 最多近一小时的封顶窗口，结束于最新观测点。 */
  windowStart: number;
  windowEnd: number;
  /** 实际绘制横轴范围：按已观测区间自适应，最长仍不超过一小时。 */
  rangeStart: number;
  rangeEnd: number;
  spanMs: number;
  points: TrendPoint[];
  segments: TrendPoint[][];
  latest: number | null;
  latestAt: number | null;
  peak: number | null;
  sampleCount: number;
};

export type TrendShape = "empty" | "flat" | "trend";

const emptyTrendView = (windowStart = 0, windowEnd = 0): TrendView => ({
  windowStart,
  windowEnd,
  rangeStart: 0,
  rangeEnd: 0,
  spanMs: 0,
  points: [],
  segments: [],
  latest: null,
  latestAt: null,
  peak: null,
  sampleCount: 0,
});

const sanitize = (samples: readonly TrendSample[]): TrendSample[] => {
  const byAt = new Map<number, TrendSample>();
  for (const sample of samples) {
    if (!sample || !Number.isFinite(sample.at) || !Number.isFinite(sample.value)) continue;
    if (sample.at < 0 || sample.value < 0) continue;
    const normalized: TrendSample = { at: sample.at, value: Math.trunc(sample.value) };
    if (sample.breakBefore === true) normalized.breakBefore = true;
    byAt.set(sample.at, normalized);
  }
  return [...byAt.values()].sort((a, b) => a.at - b.at);
};

/** 追加一份真实快照采样：忽略重复/倒退时间，裁剪到近一小时并维持有界长度。 */
export function appendTrendSample(
  samples: readonly TrendSample[],
  sample: TrendSample,
): TrendSample[] {
  if (
    !sample ||
    !Number.isFinite(sample.at) ||
    !Number.isFinite(sample.value) ||
    sample.at <= 0 ||
    sample.value < 0
  ) {
    return samples as TrendSample[];
  }
  const last = samples[samples.length - 1];
  if (last && sample.at <= last.at) return samples as TrendSample[];
  const cutoff = sample.at - TREND_WINDOW_MS;
  const kept = samples.filter(
    (item) => Number.isFinite(item.at) && Number.isFinite(item.value) && item.at >= cutoff,
  );
  const appended: TrendSample = { at: sample.at, value: Math.trunc(sample.value) };
  if (sample.breakBefore === true && kept.length > 0) appended.breakBefore = true;
  kept.push(appended);
  const bounded =
    kept.length > TREND_MAX_SAMPLES ? kept.slice(kept.length - TREND_MAX_SAMPLES) : kept;
  return bounded;
}

export type TrendMergeOptions = {
  /** 在下一个真正追加的采样前显式切开折线，例如离开任务页或隐藏窗口后返回。 */
  breakBefore?: boolean;
};

/**
 * 把当前快照中每个平台的录制房间数追加到趋势。
 * 没有快照更新时返回原对象，避免无意义重渲染；超过一小时的平台样本一并清理；
 * 重复或倒退的同时间戳不会追加样本，也不会消耗待断开的标记。
 */
export function mergeTrendSnapshots(
  previous: Record<string, TrendSample[]>,
  atMs: number,
  platforms: readonly Pick<PlatformHealth, "platform" | "recording">[],
  options: TrendMergeOptions = {},
): Record<string, TrendSample[]> {
  if (!Number.isFinite(atMs) || atMs <= 0 || platforms.length === 0) return previous;
  const breakBefore = options.breakBefore === true;
  let changed = false;
  let recorded = false;
  const seen = new Set<string>();
  const next: Record<string, TrendSample[]> = { ...previous };
  for (const platform of platforms) {
    const id = typeof platform.platform === "string" ? platform.platform.trim() : "";
    const value = platform.recording;
    if (!id || typeof value !== "number" || !Number.isFinite(value) || value < 0) continue;
    recorded = true;
    seen.add(id);
    const current = previous[id] ?? [];
    const last = current[current.length - 1];
    const willAppend = !last || atMs > last.at;
    const sample: TrendSample = { at: atMs, value };
    if (breakBefore && willAppend && current.length > 0) sample.breakBefore = true;
    const appended = appendTrendSample(current, sample);
    if (appended !== current) {
      next[id] = appended;
      changed = true;
    }
  }
  if (!recorded) return previous;
  const cutoff = atMs - TREND_WINDOW_MS;
  for (const [id, samples] of Object.entries(previous)) {
    if (seen.has(id)) continue;
    const kept = samples.filter((item) => Number.isFinite(item.at) && item.at >= cutoff);
    if (kept.length === samples.length) continue;
    changed = true;
    if (kept.length > 0) next[id] = kept;
    else delete next[id];
  }
  return changed ? next : previous;
}

export type TrendStore = {
  getTrends(): Record<string, TrendSample[]>;
  record(
    atMs: number,
    platforms: readonly Pick<PlatformHealth, "platform" | "recording">[],
  ): Record<string, TrendSample[]>;
  /** 标记任务页实例挂载；同一实例的 StrictMode 重复挂载不视作离开。 */
  attach(token: symbol): void;
  /** 组件卸载时调用：下一次真正追加的采样必须与旧时间段断开。 */
  detach(token: symbol): void;
  /** 窗口或被隐藏时调用：恢复后的下一条新采样必须断开，不跨隐藏期间连线。 */
  noteSuspension(): void;
  clear(): void;
};

/**
 * 会话级趋势缓存：组件卸载、切页或返回后仍保留最近一小时样本；
 * 只有任务页组件可见时才会调用 record，不在后台定时采样；
 * 离开任务页或隐藏后返回，即使间隔不足 15 秒也会在下一段新采样前显式断档。
 */
export function createTrendStore(): TrendStore {
  let trends: Record<string, TrendSample[]> = {};
  let activeToken: symbol | null = null;
  let lastDetachedToken: symbol | null = null;
  let detachIntroducedBreak = false;
  let resumeBreak = false;
  const hasSamples = () => Object.values(trends).some((samples) => samples.length > 0);

  const markSuspension = () => {
    if (hasSamples()) resumeBreak = true;
  };

  return {
    getTrends: () => trends,
    record(atMs, platforms) {
      const next = mergeTrendSnapshots(trends, atMs, platforms, { breakBefore: resumeBreak });
      if (next !== trends) {
        if (resumeBreak) {
          let appended = false;
          for (const platform of platforms) {
            const id = typeof platform.platform === "string" ? platform.platform.trim() : "";
            if (!id) continue;
            const nextSamples = next[id];
            if (!nextSamples || nextSamples.length === 0) continue;
            const lastNext = nextSamples[nextSamples.length - 1];
            const previousSamples = trends[id];
            const lastPrevious =
              previousSamples && previousSamples.length > 0
                ? previousSamples[previousSamples.length - 1]
                : null;
            if (lastNext.at === atMs && (!lastPrevious || lastPrevious.at !== atMs)) {
              appended = true;
              break;
            }
          }
          if (appended) resumeBreak = false;
        }
        trends = next;
      }
      return trends;
    },
    attach(token) {
      if (lastDetachedToken === token) {
        // 同一实例在 StrictMode 下立即重复挂载，撤销这次清理引入的断档；
        // 若断档在清理前已真实存在（切页/隐藏尚未消费），则保留。
        if (detachIntroducedBreak) resumeBreak = false;
        lastDetachedToken = null;
        detachIntroducedBreak = false;
      } else {
        lastDetachedToken = null;
        detachIntroducedBreak = false;
      }
      activeToken = token;
    },
    detach(token) {
      if (activeToken !== token) return;
      activeToken = null;
      lastDetachedToken = token;
      detachIntroducedBreak = !resumeBreak && hasSamples();
      if (detachIntroducedBreak) resumeBreak = true;
    },
    noteSuspension() {
      markSuspension();
    },
    clear() {
      trends = {};
      activeToken = null;
      lastDetachedToken = null;
      detachIntroducedBreak = false;
      resumeBreak = false;
    },
  };
}

/** 任务页面会话共享的真实趋势样本，最长保留一小时。 */
export const sessionTrendStore = createTrendStore();

/**
 * 最多近一小时趋势：窗口以最新观测点为终点，只保留真实采样点；
 * 横轴按实际观测范围展开，避免较短观测被固定一小时窗口压成细针；
 * 空白和超过间隔阈值的断档单独切成段，不补零、不插值、不跨断档连线。
 */
export function buildTrendView(samples: readonly TrendSample[]): TrendView {
  const ordered = sanitize(samples);
  if (ordered.length === 0) return emptyTrendView();
  const windowEnd = ordered[ordered.length - 1].at;
  const windowStart = windowEnd - TREND_WINDOW_MS;
  const retained = ordered.filter(
    (sample) => sample.at >= windowStart && sample.at <= windowEnd,
  );
  const points: TrendPoint[] = retained.map((sample) => ({
    at: sample.at,
    value: sample.value,
  }));
  if (points.length === 0) return emptyTrendView(windowStart, windowEnd);
  const segments: TrendPoint[][] = [];
  let current: TrendPoint[] = [points[0]];
  for (let index = 1; index < points.length; index += 1) {
    const sample = retained[index];
    const point = points[index];
    const previous = retained[index - 1];
    if (sample.at - previous.at > TREND_GAP_MS || sample.breakBefore === true) {
      segments.push(current);
      current = [point];
    } else {
      current.push(point);
    }
  }
  segments.push(current);
  const firstPoint = points[0];
  const latestPoint = points[points.length - 1];
  const rangeStart = firstPoint.at;
  const rangeEnd = latestPoint.at;
  return {
    windowStart,
    windowEnd,
    rangeStart,
    rangeEnd,
    spanMs: Math.max(0, rangeEnd - rangeStart),
    points,
    segments,
    latest: latestPoint.value,
    latestAt: latestPoint.at,
    peak: points.reduce((max, point) => Math.max(max, point.value), 0),
    sampleCount: points.length,
  };
}

/**
 * 零值、单样本或只有彼此断开的孤立采样没有可绘制的真实折线：
 * 用横线/文字代替独立圆点，真实多采样走势再绘制折线。
 */
export function trendShape(view: TrendView): TrendShape {
  if (view.points.length === 0) return "empty";
  const hasLine = view.segments.some((segment) => segment.length >= 2);
  if (!hasLine || (view.peak ?? 0) <= 0) return "flat";
  return "trend";
}

export type SparklinePoint = { x: number; y: number; at: number; value: number };
export type SparklineGeometry = {
  segments: SparklinePoint[][];
  latest: SparklinePoint | null;
  width: number;
  height: number;
};

/** 将分段趋势按实际观测范围映射到 SVG 坐标；空样本返回空几何，不绘制伪造基线或零点。 */
export function buildSparkline(
  view: TrendView,
  width: number,
  height: number,
  padding = 2,
): SparklineGeometry {
  if (
    view.points.length === 0 ||
    !Number.isFinite(width) ||
    !Number.isFinite(height) ||
    width <= 0 ||
    height <= 0
  ) {
    return { segments: [], latest: null, width: 0, height: 0 };
  }
  const pad = Math.max(0, Math.min(padding, width / 2, height / 2));
  const usableWidth = Math.max(0, width - pad * 2);
  const usableHeight = Math.max(0, height - pad * 2);
  const yMax = Math.max(1, view.peak ?? 0);
  const spanMs = Math.max(0, view.rangeEnd - view.rangeStart);
  const xOf = (at: number) => {
    if (spanMs <= 0) return pad + usableWidth;
    const ratio = (at - view.rangeStart) / spanMs;
    const clamped = Math.max(0, Math.min(1, ratio));
    return pad + usableWidth * clamped;
  };
  const yOf = (value: number) => {
    const ratio = Math.max(0, Math.min(1, value / yMax));
    return height - pad - usableHeight * ratio;
  };
  const segments = view.segments.map((segment) =>
    segment.map((point) => ({
      x: xOf(point.at),
      y: yOf(point.value),
      at: point.at,
      value: point.value,
    })),
  );
  const lastSegment = segments[segments.length - 1];
  const latest = lastSegment && lastSegment.length > 0 ? lastSegment[lastSegment.length - 1] : null;
  return { segments, latest, width, height };
}
