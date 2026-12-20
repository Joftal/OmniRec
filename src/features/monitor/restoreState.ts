/**
 * 295 §8 主动恢复状态：只消费后端结构化阶段/原因/次数，不解析任何展示文案。
 * 旧快照没有新增字段、或字段值不在约定枚举内时返回 null，界面不猜测状态。
 */

export const RESTORE_STAGES = [
  "checking",
  "retrying",
  "deferred",
  "paused",
  "restored",
  "checked_once",
] as const;

export const RESTORE_REASONS = [
  "unavailable",
  "lag",
  "temporary",
  "unsafe",
  "limit",
  "unstable",
  "quick_fallback",
  "credential",
] as const;

export type RestoreStage = (typeof RESTORE_STAGES)[number];
export type RestoreReason = (typeof RESTORE_REASONS)[number];

/** 含首次试录，最多 3 次。 */
export const RESTORE_MAX_ATTEMPTS = 3;

export type RestoreInfo = {
  stage: RestoreStage;
  reason: RestoreReason | null;
  /** 已尝试次数，取整并限制在 0..3。 */
  attempts: number;
};

export type RestoreSource = {
  restoreStage?: string | null;
  restoreReason?: string | null;
  restoreAttempts?: number | null;
};

export function parseRestoreInfo(
  recording: RestoreSource | null | undefined,
): RestoreInfo | null {
  if (!recording) return null;
  const rawStage =
    typeof recording.restoreStage === "string" ? recording.restoreStage.trim() : "";
  if (!(RESTORE_STAGES as readonly string[]).includes(rawStage)) return null;
  const stage = rawStage as RestoreStage;
  const rawReason =
    typeof recording.restoreReason === "string" ? recording.restoreReason.trim() : "";
  const reason =
    rawReason && (RESTORE_REASONS as readonly string[]).includes(rawReason)
      ? (rawReason as RestoreReason)
      : null;
  const rawAttempts = Number(recording.restoreAttempts);
  const attempts = Number.isFinite(rawAttempts)
    ? Math.max(0, Math.min(RESTORE_MAX_ATTEMPTS, Math.floor(rawAttempts)))
    : 0;
  return { stage, reason, attempts };
}

export type RestoreTone = "info" | "warn" | "success";

export type RestoreView = {
  stage: RestoreStage;
  reason: RestoreReason | null;
  /** 达到次数上限时按 limit 解释，仍保留后端原始 reason。 */
  effectiveReason: RestoreReason | null;
  attempts: number;
  tone: RestoreTone;
  listKey: string;
  detailKey: string;
  showAttempts: boolean;
  showNextCheck: boolean;
};

const LIST_KEYS: Record<RestoreStage, string> = {
  checking: "monitor.restoreState.listChecking",
  retrying: "monitor.restoreState.listRetrying",
  deferred: "monitor.restoreState.listDeferred",
  paused: "monitor.restoreState.listPaused",
  restored: "monitor.restoreState.listRestored",
  checked_once: "monitor.restoreState.listCheckedOnce",
};

function effectiveReasonFor(info: RestoreInfo): RestoreReason | null {
  if (info.reason === "limit") return "limit";
  if (
    info.attempts >= RESTORE_MAX_ATTEMPTS &&
    (info.reason === null || info.reason === "temporary" || info.reason === "lag")
  ) {
    return "limit";
  }
  return info.reason;
}

/** 阶段/原因/次数到文案键与元信息的结构化映射，中英文共用同一套判断。 */
export function restoreView(info: RestoreInfo | null | undefined): RestoreView | null {
  if (!info) return null;
  const effectiveReason = effectiveReasonFor(info);
  const listKey = LIST_KEYS[info.stage];
  let detailKey = "monitor.restoreState.detailPaused";
  let tone: RestoreTone = "info";
  let showAttempts = false;
  let showNextCheck = false;

  switch (info.stage) {
    case "checking":
      detailKey = "monitor.restoreState.detailChecking";
      tone = "info";
      break;
    case "restored":
      detailKey = "monitor.restoreState.detailRestored";
      tone = "success";
      break;
    case "checked_once":
      detailKey =
        effectiveReason === "credential"
          ? "monitor.restoreState.detailCheckedOnceCredential"
          : effectiveReason === "unsafe"
            ? "monitor.restoreState.detailCheckedOnceUnsafe"
            : effectiveReason === "quick_fallback"
              ? "monitor.restoreState.detailQuickFallback"
              : "monitor.restoreState.detailCheckedOnce";
      tone =
        effectiveReason === "unsafe" ||
        effectiveReason === "credential" ||
        effectiveReason === "quick_fallback"
          ? "warn"
          : "info";
      // 登录后仅检查一次：不显示剩余次数或倒计时。
      break;
    case "paused":
      switch (effectiveReason) {
        case "limit":
          detailKey = "monitor.restoreState.detailLimit";
          tone = "warn";
          break;
        case "unsafe":
          detailKey = "monitor.restoreState.detailUnsafe";
          tone = "warn";
          break;
        case "unstable":
          detailKey = "monitor.restoreState.detailUnstable";
          tone = "warn";
          break;
        case "quick_fallback":
          detailKey = "monitor.restoreState.detailQuickFallback";
          tone = "warn";
          break;
        case "credential":
          detailKey = "monitor.restoreState.detailCredential";
          tone = "warn";
          break;
        default:
          detailKey = "monitor.restoreState.detailPaused";
          tone = "info";
          break;
      }
      break;
    case "retrying":
    case "deferred":
      switch (effectiveReason) {
        case "limit":
          detailKey = "monitor.restoreState.detailLimit";
          tone = "warn";
          break;
        case "unsafe":
          detailKey = "monitor.restoreState.detailUnsafe";
          tone = "warn";
          break;
        case "unstable":
          detailKey = "monitor.restoreState.detailUnstable";
          tone = "warn";
          break;
        case "quick_fallback":
          detailKey = "monitor.restoreState.detailQuickFallback";
          tone = "warn";
          break;
        case "credential":
          detailKey = "monitor.restoreState.detailCredential";
          tone = "warn";
          break;
        case "unavailable":
        case "lag":
          detailKey = effectiveReason === "lag"
            ? "monitor.restoreState.detailLag"
            : "monitor.restoreState.detailUnavailable";
          tone = "info";
          showAttempts = info.attempts > 0;
          showNextCheck = true;
          break;
        default:
          detailKey =
            info.stage === "retrying"
              ? "monitor.restoreState.detailTemporary"
              : "monitor.restoreState.detailDeferred";
          tone = info.stage === "retrying" ? "warn" : "info";
          showAttempts = info.attempts > 0;
          showNextCheck = true;
          break;
      }
      break;
  }

  return {
    stage: info.stage,
    reason: info.reason,
    effectiveReason,
    attempts: info.attempts,
    tone,
    listKey,
    detailKey,
    showAttempts,
    showNextCheck,
  };
}

export type RestoreTranslate = (
  key: string,
  params?: Record<string, string>,
) => string;

export type RestoreNames = {
  target: string;
  actual: string;
  line: string;
};

export type RestoreCopy = {
  stage: RestoreStage;
  reason: RestoreReason | null;
  tone: RestoreTone;
  /** 列表/卡片里的短状态。 */
  short: string;
  /** 详情里的完整说明。 */
  detail: string;
  /** 次数与下次检查时间等补充行；旧数据不会凭空生成。 */
  meta: string[];
  attempts: number;
};

function nameOr(value: string | null | undefined, fallback: string): string {
  const text = (value ?? "").trim();
  return text || fallback;
}

export function formatRestore(
  info: RestoreInfo | null | undefined,
  names: RestoreNames,
  translate: RestoreTranslate,
): RestoreCopy | null {
  const view = restoreView(info);
  if (!view || !info) return null;
  const params: Record<string, string> = {
    target: nameOr(names.target, "—"),
    actual: nameOr(names.actual, "—"),
    line: nameOr(names.line, "—"),
    attempts: String(info.attempts),
  };
  const meta: string[] = [];
  if (view.showAttempts) {
    meta.push(translate("monitor.restoreState.attempts", { attempts: String(info.attempts) }));
  }
  if (view.showNextCheck) {
    meta.push(translate("monitor.restoreState.nextCheck"));
  }
  return {
    stage: view.stage,
    reason: view.reason,
    tone: view.tone,
    short: translate(view.listKey, params),
    detail: translate(view.detailKey, params),
    meta,
    attempts: info.attempts,
  };
}
