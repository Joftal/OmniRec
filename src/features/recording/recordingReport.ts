import type { RecordingReport } from "../../lib/ipc";
import {
  qualityIdentityKey,
  stripQualityMediaSuffix,
} from "./mediaSpecCore.ts";

export type ReportChange = RecordingReport["changes"][number];

export type ReportLine = {
  kind: "summary" | "gap" | "retained" | "pending" | "change" | "extra";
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
type DeliveryState = "continuing" | "pending" | "joined" | "separate" | "unknown";

const GENERIC_LINE_NAMES = new Set([
  "cdn",
  "flv",
  "hls",
  "ts",
  "unknown",
  "auto",
  "none",
  "null",
  "n/a",
  "default",
]);
const SENSITIVE_LINE_TERMS = [
  "cookie",
  "sessdata",
  "bili_jct",
  "ttwid",
  "authorization",
  "bearer ",
  "token",
  "secret",
  "auth_key",
  "wssecret",
  "signature",
  "password",
  "passwd",
];
const INTERNAL_LINE_PREFIXES = [
  "cdn-",
  "cdn_",
  "pull-",
  "push-",
  "node-",
  "line-",
  "line_",
  "room-",
  "id-",
];
const INTERNAL_LINE_SUBSTRINGS = [
  "--",
  "scdn",
  "gotcha",
  "bilivideo",
  "douyincdn",
  "douyucdn",
  "huyacdn",
];
const INTERNAL_LINE_SUFFIXES = [
  "-h5",
  "_h5",
  "-flv",
  "_flv",
  "-hls",
  "_hls",
  "-rtmp",
  "_rtmp",
  "-cdn",
  "_cdn",
];
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const HEX_ID_RE = /^[0-9a-f]{16,}$/i;
const DIGITS_RE = /^\d+$/;
const HUYA_CODE_RE = /^(?:AL|TX|HS|WS)\d*$/;
const CDN_SHORT_TAG_RE = /^[A-Za-z]{1,3}\d+[A-Za-z0-9]*$/;
const MACHINE_LINE_RE = /^[a-z0-9][a-z0-9._-]*$/;
const DOMAIN_TLD_RE = /\.[A-Za-z]{2,}/;
const DOMAIN_PAIR_RE = /[A-Za-z0-9-]+\.[A-Za-z0-9-]+/;
const TOKEN_SPLIT_RE = /[\s()（）[\]【】{}<>,，。;；、|]+/;
const UNSAFE_LINE_CHARS_RE = /[\/\\?&=;:@%[\]<>"']/;
const CONTROL_CHARS_RE = /[\u0000-\u001f\u007f]/;
const ASCII_RE = /^[\x00-\x7f]*$/;

function normalizeDelivery(value: unknown, sameSession: boolean): DeliveryState {
  if (value === "continuing") return sameSession ? "continuing" : "unknown";
  if (value === "pending" || value === "joined" || value === "separate") return value;
  return "unknown";
}

function stripLineFormatSuffix(value: string): string {
  let s = value.trim();
  while (s) {
    const match = /^(.*\S)\s+(flv|hls|ts)$/i.exec(s);
    if (!match) break;
    const head = match[1].trimEnd().replace(/·+$/, "").trimEnd();
    if (!head) break;
    s = head;
  }
  return s;
}

function normalizeLineKey(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const stripped = stripLineFormatSuffix(value);
  if (!stripped || /^(?:flv|hls|ts)$/i.test(stripped)) return null;
  return stripped;
}

function isDomainOrIp(value: string): boolean {
  const normalized = value.replaceAll("．", ".");
  if (!normalized.includes(".")) return false;
  if (ASCII_RE.test(normalized)) return true;
  return DOMAIN_TLD_RE.test(normalized) || DOMAIN_PAIR_RE.test(normalized);
}

function isInternalToken(token: string): boolean {
  if (!token || !ASCII_RE.test(token)) return false;
  if (
    UUID_RE.test(token) ||
    HEX_ID_RE.test(token) ||
    HUYA_CODE_RE.test(token) ||
    CDN_SHORT_TAG_RE.test(token)
  ) {
    return true;
  }
  const lower = token.toLowerCase();
  if (INTERNAL_LINE_PREFIXES.some((prefix) => lower.startsWith(prefix))) return true;
  return INTERNAL_LINE_SUFFIXES.some((suffix) => lower.endsWith(suffix));
}

/** 前端纵深防御：与后端 sanitize_line_name 对齐，绝不展示 URL、域名（含混中文）、IP、签名或内部节点 ID。 */
export function safeLineName(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const raw = value.trim();
  if (!raw || CONTROL_CHARS_RE.test(raw) || [...raw].length > 64) return null;
  const key = normalizeLineKey(raw);
  if (!key || [...key].length > 64) return null;
  if (key.includes("://") || UNSAFE_LINE_CHARS_RE.test(key)) return null;
  const lower = key.toLowerCase();
  if (GENERIC_LINE_NAMES.has(lower)) return null;
  if (SENSITIVE_LINE_TERMS.some((term) => lower.includes(term))) return null;
  if (DIGITS_RE.test(key) || UUID_RE.test(key) || HEX_ID_RE.test(key)) return null;
  if (MACHINE_LINE_RE.test(key) && /[0-9._-]/.test(key)) return null;
  if (isDomainOrIp(key)) return null;
  if (INTERNAL_LINE_SUBSTRINGS.some((part) => lower.includes(part))) return null;
  if (key.split(TOKEN_SPLIT_RE).some(isInternalToken)) return null;
  return key;
}

function cleanCount(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value)
    ? Math.max(0, Math.floor(value))
    : 0;
}

export function cleanGapMs(value: unknown): number | null {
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

function cleanQuality(
  value: unknown,
  localize: (value: string) => string,
): { raw: string; text: string; key: string } | null {
  if (typeof value !== "string") return null;
  const cleaned = stripQualityMediaSuffix(value);
  if (!cleaned) return null;
  const key = qualityIdentityKey(cleaned);
  if (!key) return null;
  const localized = localize(cleaned).trim();
  return { raw: cleaned, text: localized || cleaned, key };
}

function cleanLine(
  value: unknown,
  localize: (value: string) => string,
): { raw: string; text: string } | null {
  const safe = safeLineName(value);
  if (!safe) return null;
  const localized = localize(safe).trim();
  return { raw: safe, text: localized || safe };
}

function formatChangeText(
  translate: Translate,
  delivery: DeliveryState,
  sameSession: boolean,
  baseKey: string,
  separateKey: string,
  mainParams: Record<string, string>,
  joinedOverrideKey?: string,
): string {
  if (delivery === "separate") {
    return translate(separateKey, mainParams);
  }
  if (delivery === "joined") {
    if (joinedOverrideKey) return translate(joinedOverrideKey, mainParams);
    return translate("recordingReport.deliveryJoined", {
      change: translate(baseKey, mainParams),
    });
  }
  if (delivery === "continuing") {
    return translate("recordingReport.deliveryContinuing", {
      change: translate(baseKey, mainParams),
    });
  }
  if (delivery === "pending") {
    return translate(
      sameSession
        ? "recordingReport.deliverySameSessionPending"
        : "recordingReport.deliveryPending",
      { change: translate(baseKey, mainParams) },
    );
  }
  return translate("recordingReport.deliveryUnknown", {
    change: translate(baseKey, mainParams),
  });
}

function formatChange(
  change: ReportChange | null | undefined,
  translate: Translate,
  options: ReportFormatOptions,
  detail: boolean,
): ReportLine[] {
  if (!change || typeof change !== "object") return [];
  const oldId = typeof change.oldId === "string" ? change.oldId.trim() : "";
  const newId = typeof change.newId === "string" ? change.newId.trim() : "";
  const sameSession = Boolean(oldId) && oldId === newId;
  const reason = typeof change.reason === "string" ? change.reason.trim().toLowerCase() : "";
  const delivery = normalizeDelivery(change.delivery, sameSession);
  const localizeQuality = options.localizeQuality ?? ((value: string) => value);
  const localizeLine = options.localizeLine ?? ((value: string) => value);
  const localizeCodec = options.localizeCodec ?? defaultCodecLabel;
  const localizeFormat = options.localizeFormat ?? defaultFormatLabel;

  const fromQuality = cleanQuality(change.fromQuality, localizeQuality);
  const toQuality = cleanQuality(change.toQuality, localizeQuality);
  const fromFormat = cleanText(change.fromFormat, localizeFormat);
  const toFormat = cleanText(change.toFormat, localizeFormat);
  const fromCodec = cleanText(change.fromCodec, localizeCodec);
  const toCodec = cleanText(change.toCodec, localizeCodec);
  const fromLine = cleanLine(change.fromLine, localizeLine);
  const toLine = cleanLine(change.toLine, localizeLine);
  const rawFromLineKey = normalizeLineKey(change.fromLine);
  const rawToLineKey = normalizeLineKey(change.toLine);

  const qualityChanged = Boolean(
    fromQuality && toQuality && fromQuality.key !== toQuality.key,
  );
  const qualityNamesDistinct = Boolean(
    fromQuality &&
      toQuality &&
      fromQuality.key !== toQuality.key &&
      !sameValue(fromQuality.text, toQuality.text),
  );
  const sameQuality =
    fromQuality && toQuality && fromQuality.key === toQuality.key ? fromQuality : null;
  const codecChanged = Boolean(fromCodec && toCodec && !sameValue(fromCodec.raw, toCodec.raw));
  const formatChanged = Boolean(fromFormat && toFormat && !sameValue(fromFormat.raw, toFormat.raw));
  const lineNamesChanged = Boolean(fromLine && toLine && !sameValue(fromLine.raw, toLine.raw));
  const rawLineChanged = Boolean(
    rawFromLineKey && rawToLineKey && !sameValue(rawFromLineKey, rawToLineKey),
  );
  const lineChanged = lineNamesChanged || rawLineChanged || change.lineChanged === true;

  let baseKey = "recordingReport.changeUnknownBase";
  let separateKey = "recordingReport.changeUnknown";
  let joinedOverrideKey: string | undefined;
  let mainParams: Record<string, string> = {};
  let promotedQualityFromLine = false;

  if (LEGACY_SPLIT_REASONS.has(reason)) {
    baseKey = "recordingReport.changeLegacyBase";
    separateKey = "recordingReport.changeLegacy";
  } else if (reason === "quality") {
    // reason=quality 由后端按真实档位变化确认；即使展示名相同也必须保留交付语义，
    // 名称可区分时展示原/新名，否则使用通用“录制画质已变化”。
    if (fromQuality && toQuality && qualityNamesDistinct) {
      baseKey = "recordingReport.changeQualityBase";
      separateKey = "recordingReport.changeQuality";
      mainParams = { from: fromQuality.text, to: toQuality.text };
    } else {
      baseKey = "recordingReport.changeQualityGenericBase";
      separateKey = "recordingReport.changeQualityGeneric";
    }
  } else if (reason === "codec") {
    if (codecChanged && fromCodec && toCodec) {
      baseKey = "recordingReport.changeCodecBase";
      separateKey = "recordingReport.changeCodec";
      mainParams = { from: fromCodec.text, to: toCodec.text };
    }
  } else if (reason === "format") {
    if (formatChanged && fromFormat && toFormat) {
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
    if (qualityChanged && fromQuality && toQuality) {
      // 304 §5.3：线路和画质同时变化时，主提示说明画质变化，线路作为补充（摘要与详情都保留）。
      promotedQualityFromLine = true;
      if (qualityNamesDistinct) {
        baseKey = "recordingReport.changeQualityBase";
        separateKey = "recordingReport.changeQuality";
        mainParams = { from: fromQuality.text, to: toQuality.text };
      } else {
        baseKey = "recordingReport.changeQualityGenericBase";
        separateKey = "recordingReport.changeQualityGeneric";
      }
    } else if (lineNamesChanged && fromLine && toLine) {
      if (sameQuality) {
        baseKey = "recordingReport.changeLineSameQualityBase";
        separateKey = "recordingReport.changeLineSameQuality";
      } else {
        baseKey = "recordingReport.changeLineBase";
        separateKey = "recordingReport.changeLine";
      }
      mainParams = { from: fromLine.text, to: toLine.text };
    } else if (sameQuality) {
      baseKey = "recordingReport.changeLineMissingSameQualityBase";
      separateKey = "recordingReport.changeLineMissingSameQuality";
      joinedOverrideKey = "recordingReport.changeLineMissingSameQualityJoined";
    } else {
      baseKey = "recordingReport.changeLineMissingBase";
      separateKey = "recordingReport.changeLineMissing";
      joinedOverrideKey = "recordingReport.changeLineMissingJoined";
    }
  }

  const changeText = formatChangeText(
    translate,
    delivery,
    sameSession,
    baseKey,
    separateKey,
    mainParams,
    joinedOverrideKey,
  );
  const changeTone: ReportLine["tone"] =
    delivery === "pending" || delivery === "continuing" ? "info" : "neutral";
  const lines: ReportLine[] = [{ kind: "change", tone: changeTone, text: changeText }];

  const extras: string[] = [];
  if (promotedQualityFromLine) {
    extras.push(
      lineNamesChanged && fromLine && toLine
        ? translate("recordingReport.extraLine", { from: fromLine.text, to: toLine.text })
        : translate("recordingReport.extraLineMissing"),
    );
  }
  if (detail && KNOWN_REASONS.has(reason)) {
    if (reason !== "quality" && !promotedQualityFromLine && qualityChanged && fromQuality && toQuality) {
      extras.push(
        qualityNamesDistinct
          ? translate("recordingReport.extraQuality", {
              from: fromQuality.text,
              to: toQuality.text,
            })
          : translate("recordingReport.extraQualityChanged"),
      );
    }
    if (reason !== "codec" && codecChanged && fromCodec && toCodec) {
      extras.push(
        translate("recordingReport.extraCodec", { from: fromCodec.text, to: toCodec.text }),
      );
    }
    if (reason !== "format" && formatChanged && fromFormat && toFormat) {
      extras.push(
        translate("recordingReport.extraFormat", { from: fromFormat.text, to: toFormat.text }),
      );
    }
    if (reason !== "line") {
      if (lineNamesChanged && fromLine && toLine) {
        extras.push(
          translate("recordingReport.extraLine", { from: fromLine.text, to: toLine.text }),
        );
      } else if (lineChanged) {
        extras.push(translate("recordingReport.extraLineMissing"));
      }
    }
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

function pushRetainedLine(
  lines: ReportLine[],
  translate: Translate,
  count: number,
  oneKey: string,
  manyKey: string,
  tone: ReportLine["tone"],
): void {
  if (count <= 0) return;
  lines.push({
    kind: "retained",
    tone,
    text: translate(count === 1 ? oneKey : manyKey, { n: String(count) }),
  });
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
    const singleKey = recovered
      ? detail ? "recordingReport.resumedOnceDetail" : "recordingReport.resumedOnce"
      : detail ? "recordingReport.interruptedOnceDetail" : "recordingReport.interruptedOnce";
    lines.push({
      kind: "summary",
      tone: "neutral",
      text: translate(interruptions === 1 ? singleKey : key, {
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
  const retainedChat = cleanCount(report.retainedChat);
  const retainedOverlap = cleanCount(report.retainedOverlap);
  const retainedCut = cleanCount(report.retainedCut);
  const retainedTotal = cleanCount(report.retainedJoins);
  const retainedUnclassified = Math.max(
    0,
    retainedTotal - retainedChat - retainedOverlap - retainedCut,
  );
  pushRetainedLine(
    lines,
    translate,
    retainedChat,
    "recordingReport.retainedChatOne",
    "recordingReport.retainedChatMany",
    "info",
  );
  pushRetainedLine(
    lines,
    translate,
    retainedOverlap,
    "recordingReport.retainedOverlapOne",
    "recordingReport.retainedOverlapMany",
    "warn",
  );
  pushRetainedLine(
    lines,
    translate,
    retainedCut,
    "recordingReport.retainedCutOne",
    "recordingReport.retainedCutMany",
    "warn",
  );
  pushRetainedLine(
    lines,
    translate,
    retainedUnclassified,
    "recordingReport.retainedJoinsOne",
    "recordingReport.retainedJoinsMany",
    "warn",
  );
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
