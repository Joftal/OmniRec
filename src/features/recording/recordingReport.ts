import type { RecordingReport } from "../../lib/ipc";

export type ReportChange = RecordingReport["changes"][number];

export type ReportLine = {
  kind: "summary" | "gap" | "pending" | "change" | "extra";
  tone: "neutral" | "warn" | "info";
  text: string;
};

export type ReportFormatOptions = {
  /** 录像详情等需要列出同一处交接的其他已确认变化时传 true。 */
  detail?: boolean;
  localizeQuality?: (value: string) => string;
  localizeLine?: (value: string) => string;
  localizeCodec?: (value: string) => string;
  localizeFormat?: (value: string) => string;
};

type Translate = (key: string, params?: Record<string, string>) => string;

const LEGACY_SPLIT_REASONS = new Set(["quality_upgrade", "quality_upgraded"]);
const KNOWN_REASONS = new Set(["quality", "codec", "format", "line"]);
type DeliveryState = "pending" | "joined" | "separate" | "unknown";

function normalizeDelivery(value: unknown): DeliveryState {
  if (value === "pending" || value === "joined" || value === "separate") return value;
  return "unknown";
}

function cleanCount(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value)
    ? Math.max(0, Math.floor(value))
    : 0;
}

function cleanGapMs(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) && value > 0
    ? Math.round(value)
    : null;
}

function cleanText(value: unknown, localize: (value: string) => string): { raw: string; text: string } | null {
  if (typeof value !== "string") return null;
  const raw = value.trim();
  if (!raw) return null;
  const localized = localize(raw).trim();
  return { raw, text: localized || raw };
}

function defaultCodecLabel(value: string): string {
  const codec = value.trim();
  const lower = codec.toLowerCase();
  if (lower === "h264") return "H.264";
  if (lower === "h265" || lower === "hevc") return "H.265";
  if (lower === "av1") return "AV1";
  return codec.toUpperCase();
}

function defaultFormatLabel(value: string): string {
  return value.trim().toUpperCase();
}

function sameValue(a: string, b: string): boolean {
  return a.trim().toLowerCase() === b.trim().toLowerCase();
}

/** 确认缺口按秒展示，最多保留一位小数；0.5 秒以下仍显示 0.1，避免说成 0 秒。 */
export function formatGapSeconds(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return "0";
  const seconds = Math.max(0.1, Math.round(ms / 100) / 10);
  return String(Number(seconds.toFixed(1)));
}

function formatChange(
  change: ReportChange | null | undefined,
  translate: Translate,
  options: ReportFormatOptions,
  detail: boolean,
): ReportLine[] {
  if (!change || typeof change !== "object") return [];
  const reason = typeof change.reason === "string" ? change.reason.trim().toLowerCase() : "";
  const delivery = normalizeDelivery(change.delivery);
  const localizeQuality = options.localizeQuality ?? ((value: string) => value);
  const localizeLine = options.localizeLine ?? ((value: string) => value);
  const localizeCodec = options.localizeCodec ?? defaultCodecLabel;
  const localizeFormat = options.localizeFormat ?? defaultFormatLabel;

  const fromQuality = cleanText(change.fromQuality, localizeQuality);
  const toQuality = cleanText(change.toQuality, localizeQuality);
  const fromFormat = cleanText(change.fromFormat, localizeFormat);
  const toFormat = cleanText(change.toFormat, localizeFormat);
  const fromCodec = cleanText(change.fromCodec, localizeCodec);
  const toCodec = cleanText(change.toCodec, localizeCodec);
  const fromLine = cleanText(change.fromLine, localizeLine);
  const toLine = cleanText(change.toLine, localizeLine);

  let baseKey = "recordingReport.changeUnknownBase";
  let separateKey = "recordingReport.changeUnknown";
  let mainParams: Record<string, string> = {};
  if (LEGACY_SPLIT_REASONS.has(reason)) {
    baseKey = "recordingReport.changeLegacyBase";
    separateKey = "recordingReport.changeLegacy";
  } else if (reason === "quality") {
    if (fromQuality && toQuality && !sameValue(fromQuality.raw, toQuality.raw)) {
      baseKey = "recordingReport.changeQualityBase";
      separateKey = "recordingReport.changeQuality";
      mainParams = { from: fromQuality.text, to: toQuality.text };
    }
  } else if (reason === "codec") {
    if (fromCodec && toCodec && !sameValue(fromCodec.raw, toCodec.raw)) {
      baseKey = "recordingReport.changeCodecBase";
      separateKey = "recordingReport.changeCodec";
      mainParams = { from: fromCodec.text, to: toCodec.text };
    }
  } else if (reason === "format") {
    if (fromFormat && toFormat && !sameValue(fromFormat.raw, toFormat.raw)) {
      const sameQuality =
        fromQuality && toQuality && sameValue(fromQuality.raw, toQuality.raw) ? fromQuality : null;
      if (sameQuality) {
        baseKey = "recordingReport.changeFormatSameQualityBase";
        separateKey = "recordingReport.changeFormatSameQuality";
        mainParams = {
          quality: sameQuality.text,
          from: fromFormat.text,
          to: toFormat.text,
        };
      } else {
        baseKey = "recordingReport.changeFormatBase";
        separateKey = "recordingReport.changeFormat";
        mainParams = { from: fromFormat.text, to: toFormat.text };
      }
    }
  } else if (reason === "line") {
    if (fromLine && toLine && !sameValue(fromLine.raw, toLine.raw)) {
      baseKey = "recordingReport.changeLineBase";
      separateKey = "recordingReport.changeLine";
      mainParams = { from: fromLine.text, to: toLine.text };
    }
  }

  const changeText =
    delivery === "separate"
      ? translate(separateKey, mainParams)
      : translate(
          delivery === "pending"
            ? "recordingReport.deliveryPending"
            : delivery === "joined"
              ? "recordingReport.deliveryJoined"
              : "recordingReport.deliveryUnknown",
          { change: translate(baseKey, mainParams) },
        );
  const lines: ReportLine[] = [{ kind: "change", tone: "neutral", text: changeText }];
  if (!detail || !KNOWN_REASONS.has(reason)) return lines;

  const extras: string[] = [];
  if (
    reason !== "quality" &&
    fromQuality &&
    toQuality &&
    !sameValue(fromQuality.raw, toQuality.raw)
  ) {
    extras.push(
      translate("recordingReport.extraQuality", { from: fromQuality.text, to: toQuality.text }),
    );
  }
  if (reason !== "codec" && fromCodec && toCodec && !sameValue(fromCodec.raw, toCodec.raw)) {
    extras.push(
      translate("recordingReport.extraCodec", { from: fromCodec.text, to: toCodec.text }),
    );
  }
  if (reason !== "format" && fromFormat && toFormat && !sameValue(fromFormat.raw, toFormat.raw)) {
    extras.push(
      translate("recordingReport.extraFormat", { from: fromFormat.text, to: toFormat.text }),
    );
  }
  if (reason !== "line" && fromLine && toLine && !sameValue(fromLine.raw, toLine.raw)) {
    extras.push(translate("recordingReport.extraLine", { from: fromLine.text, to: toLine.text }));
  }
  if (extras.length > 0) {
    lines.push({
      kind: "extra",
      tone: "neutral",
      text: translate("recordingReport.alsoChanged", {
        detail: extras.join(translate("recordingReport.listSeparator")),
      }),
    });
  }
  return lines;
}

/**
 * 把后端汇总转成简洁的界面文案。没有历史数据或没有任何可报告内容时返回空，
 * 绝不推断成“全程完整”或“漏录 0 秒”。
 */
export function formatRecordingReport(
  report: RecordingReport | null | undefined,
  translate: Translate,
  options: ReportFormatOptions = {},
): ReportLine[] {
  if (!report || typeof report !== "object") return [];
  const detail = Boolean(options.detail);
  const lines: ReportLine[] = [];
  const interruptions = cleanCount(report.interruptions);
  const recovered = Math.min(cleanCount(report.recovered), interruptions);
  if (interruptions > 0) {
    const key =
      recovered >= interruptions
        ? detail
          ? "recordingReport.interruptedRecoveredDetail"
          : "recordingReport.interruptedRecovered"
        : recovered > 0
          ? detail
            ? "recordingReport.interruptedPartialDetail"
            : "recordingReport.interruptedPartial"
          : detail
            ? "recordingReport.interruptedOnlyDetail"
            : "recordingReport.interruptedOnly";
    lines.push({
      kind: "summary",
      tone: "neutral",
      text: translate(key, {
        n: String(interruptions),
        recovered: String(recovered),
      }),
    });
  }
  if (report.possibleGap === true) {
    lines.push({
      kind: "gap",
      tone: "warn",
      text: translate(
        detail ? "recordingReport.possibleGapDetail" : "recordingReport.possibleGap",
      ),
    });
  }
  const gapMs = cleanGapMs(report.confirmedGapMs);
  if (gapMs !== null) {
    lines.push({
      kind: "gap",
      tone: "warn",
      text: translate("recordingReport.confirmedGap", { seconds: formatGapSeconds(gapMs) }),
    });
  }
  const retained = cleanCount(report.retainedJoins);
  if (retained > 0) {
    lines.push({
      kind: "extra",
      tone: "warn",
      text: translate("recordingReport.retainedJoins", { n: String(retained) }),
    });
  }
  if (report.pendingDelivery === true) {
    lines.push({
      kind: "pending",
      tone: "info",
      text: translate("recordingReport.pendingDelivery"),
    });
  }
  if (Array.isArray(report.changes)) {
    for (const change of report.changes) {
      lines.push(...formatChange(change, translate, options, detail));
    }
  }
  return lines;
}

/** 整理查询标识：去空、去重并保持调用方顺序。 */
export function normalizeReportIds(ids: readonly (string | null | undefined)[]): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (const raw of ids) {
    if (typeof raw !== "string") continue;
    const id = raw.trim();
    if (!id || seen.has(id)) continue;
    seen.add(id);
    out.push(id);
  }
  return out;
}

/** 只接受当前仍在展示的 ID，并用本次结果替换这些 ID；缺失 key 会移除旧结果。 */
export function applyReportResults(
  activeIds: readonly (string | null | undefined)[],
  fresh: Readonly<Record<string, RecordingReport>> | null | undefined,
): Record<string, RecordingReport> {
  return mergeReportResults({}, activeIds, activeIds, fresh);
}

/**
 * 局部刷新：只替换本次刷新命中的 ID，其他仍可见项保留已有结果；
 * 被刷新但响应缺少 key 的项会移除旧结果，避免把过期报告当作最新数据。
 */
export function mergeReportResults(
  previous: Readonly<Record<string, RecordingReport>> | null | undefined,
  activeIds: readonly (string | null | undefined)[],
  refreshedIds: readonly (string | null | undefined)[],
  fresh: Readonly<Record<string, RecordingReport>> | null | undefined,
): Record<string, RecordingReport> {
  const active = normalizeReportIds(activeIds);
  const refreshed = new Set(normalizeReportIds(refreshedIds));
  const next: Record<string, RecordingReport> = {};
  for (const id of active) {
    if (refreshed.has(id)) {
      if (
        fresh &&
        typeof fresh === "object" &&
        Object.prototype.hasOwnProperty.call(fresh, id) &&
        fresh[id]
      ) {
        next[id] = fresh[id];
      }
    } else if (
      previous &&
      typeof previous === "object" &&
      Object.prototype.hasOwnProperty.call(previous, id) &&
      previous[id]
    ) {
      next[id] = previous[id];
    }
  }
  return next;
}

/** 任务详情对应的录制报告标识：优先当前录制任务，其次场次/首个带会话的任务。 */
export function reportIdForRun(
  run:
    | {
        id: string;
        tasks?: ReadonlyArray<{ kind?: string | null; sessionId?: string | null }>;
      }
    | null
    | undefined,
  recording?: { taskId?: string | null; sessionId?: string | null } | null,
): string | null {
  const recordingTask = recording?.taskId?.trim();
  if (recordingTask) return recordingTask;
  const recordingSession = recording?.sessionId?.trim();
  if (recordingSession) return recordingSession;
  if (!run) return null;
  if (run.id.startsWith("session:")) {
    const sessionId = run.id.slice("session:".length).trim();
    if (sessionId) return sessionId;
  }
  const tasks = run.tasks ?? [];
  const withSession = tasks.filter((task) => task.sessionId?.trim());
  const preferred =
    withSession.find((task) => task.kind === "record") ?? withSession[0] ?? null;
  return preferred?.sessionId?.trim() || null;
}

type ReportWaiter = {
  ids: string[];
  resolve: (reports: Record<string, RecordingReport>) => void;
  reject: (error: unknown) => void;
};

/**
 * 合并同一微任务内的多处查询为一个请求；每个调用只拿到自己请求的 key。
 * 过期结果由调用方的序号/当前 ID 判断，不在这里丢弃事件后的新请求。
 */
export function createRecordingReportBatcher(
  fetchReports: (ids: string[]) => Promise<Record<string, RecordingReport>>,
) {
  let pendingIds = new Set<string>();
  let waiters: ReportWaiter[] = [];
  let scheduled = false;

  async function flush() {
    scheduled = false;
    const ids = [...pendingIds];
    const current = waiters;
    pendingIds = new Set();
    waiters = [];
    try {
      const result = await fetchReports(ids);
      for (const waiter of current) {
        const subset: Record<string, RecordingReport> = {};
        for (const id of waiter.ids) {
          if (
            result &&
            Object.prototype.hasOwnProperty.call(result, id) &&
            result[id]
          ) {
            subset[id] = result[id];
          }
        }
        waiter.resolve(subset);
      }
    } catch (error) {
      for (const waiter of current) waiter.reject(error);
    }
  }

  return {
    load(idsInput: readonly (string | null | undefined)[]): Promise<Record<string, RecordingReport>> {
      const ids = normalizeReportIds(idsInput);
      if (ids.length === 0) return Promise.resolve({});
      return new Promise((resolve, reject) => {
        waiters.push({ ids, resolve, reject });
        for (const id of ids) pendingIds.add(id);
        if (!scheduled) {
          scheduled = true;
          void Promise.resolve().then(flush);
        }
      });
    },
  };
}
