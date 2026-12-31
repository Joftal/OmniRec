import { formatViewFailure } from "../features/watch/playbackErrorText.ts";
import { recordingNoticeDetail } from "../features/tasks/taskEventText.ts";
import { sanitizeDisplayText } from "./describeError.ts";

export interface NoticeInput {
  roomId?: string;
  kind: string;
  hostName: string;
  detail?: string | null;
  incidentId?: string | null;
  platforms?: readonly string[] | null;
  purposes?: readonly string[] | null;
  waitingCount?: number | null;
  code?: string | null;
}

export interface NoticePreferences {
  notifyEnabled: boolean;
  notifyError: boolean;
  notifyAuth: boolean;
}

export type NoticeToastType = "success" | "info" | "warning" | "error";

export interface FormattedAppNotice {
  title: string;
  body: string;
  toastType: NoticeToastType;
  /** 应用内通知的定位操作。 */
  actionLabel?: string;
}

export const PROXY_NOTICE_KIND = "proxy_unavailable";
/** 打开代理设置页的事件名与一次性页面入口键，设置页首次挂载时读取。 */
export const OPEN_PROXY_EVENT = "omnirec:open-proxy";
export const PROXY_SETTINGS_ENTRY_KEY = "omnirec.settings.openPage";
export const PROXY_SETTINGS_PAGE = "proxy";

const KNOWN_PLATFORMS = new Set(["bilibili", "douyu", "huya", "douyin", "soop"]);
const QR_PLATFORMS = new Set(["bilibili", "douyu", "huya"]);
const PROXY_DERIVED_KINDS = new Set([
  "view_failed",
  "failed",
  "credential_expired",
  "account_error",
  "account_failed",
]);

/** 按事件语义归属通知开关：开录/停录/画质调整归录制通知，登录失效归账号通知，其余归异常通知。 */
export function isAppNoticeAllowed(kind: string, settings: NoticePreferences): boolean {
  if (kind === "credential_expired" || kind === "soop_storage_pending") return settings.notifyAuth;
  if (kind === PROXY_NOTICE_KIND) return settings.notifyError;
  if (
    kind === "started" ||
    kind === "ended" ||
    kind === "quality_fallback" ||
    kind === "quality_above" ||
    kind === "quality_upgraded" ||
    kind === "quality_upgrade"
  ) {
    return settings.notifyEnabled;
  }
  return settings.notifyError;
}

export function isProxyNoticeKind(kind: string): boolean {
  return kind === PROXY_NOTICE_KIND;
}

/** 代理结构化原因码（双路不可用、配置错误、目标受限、旧线路等）。 */
export function isProxyErrorCode(code: unknown): code is string {
  return typeof code === "string" && code.startsWith("proxy_");
}

/**
 * 同一代理故障派生的观看/录制/账号事件带结构化代理原因码时只做行内说明，
 * 不再走第二通道弹窗；磁盘告警、真实登录失效等没有代理原因码，保持原语义。
 */
export function isProxyDerivedNotice(notice: { kind?: unknown; code?: unknown }): boolean {
  return (
    typeof notice.kind === "string" &&
    PROXY_DERIVED_KINDS.has(notice.kind) &&
    isProxyErrorCode(notice.code)
  );
}

/** 前端捕获的 IPC 错误若直接来自代理阻断，已有设置页/行内状态，不再额外 toast。 */
export function isProxyError(error: unknown): boolean {
  if (!error || typeof error !== "object") return false;
  return isProxyErrorCode((error as { code?: unknown }).code);
}

/** 前台只走可跳转的设置 Toast，后台只尝试一次系统通知。 */
export function chooseProxyNoticeChannel(background: boolean): "toast" | "system" {
  return background ? "system" : "toast";
}

export function normalizeProxyPlatforms(platforms: readonly string[] | null | undefined): string[] {
  const out: string[] = [];
  if (!platforms) return out;
  for (const raw of platforms) {
    if (typeof raw !== "string") continue;
    const id = raw.trim().toLowerCase();
    if (!id || out.includes(id)) continue;
    out.push(id);
  }
  return out;
}

export function formatProxyPlatforms(
  platforms: readonly string[] | null | undefined,
  translate: (key: string, params?: Record<string, string>) => string,
): string {
  const list = normalizeProxyPlatforms(platforms);
  const separator = translate("notice.proxyUnavailable.listSeparator");
  return list
    .map((platform) =>
      KNOWN_PLATFORMS.has(platform) ? translate(`platformName.${platform}`) : platform,
    )
    .join(separator);
}

/** 代理双路故障的独立汇总格式：平台去重、等待数为 0 时省略录制数量。 */
export function formatProxyNotice(
  notice: NoticeInput,
  translate: (key: string, params?: Record<string, string>) => string,
): FormattedAppNotice {
  const formattedPlatforms = formatProxyPlatforms(notice.platforms, translate);
  const platforms =
    formattedPlatforms || translate("notice.proxyUnavailable.unknownPlatform");
  const waiting =
    typeof notice.waitingCount === "number" &&
    Number.isFinite(notice.waitingCount) &&
    notice.waitingCount > 0
      ? Math.floor(notice.waitingCount)
      : 0;
  const title = translate("notice.proxyUnavailable.title", { platforms });
  const body =
    waiting > 0
      ? translate("notice.proxyUnavailable.body", { waiting: String(waiting) })
      : translate("notice.proxyUnavailable.bodyNoWaiting");
  return {
    title,
    body,
    toastType: "error",
    actionLabel: translate("notice.proxyUnavailable.openSettings"),
  };
}

export function formatAppNotice(
  notice: NoticeInput,
  translate: (key: string, params?: Record<string, string>) => string,
  localizeQuality: (value: string) => string = (value) => value,
): FormattedAppNotice {
  if (notice.kind === PROXY_NOTICE_KIND) {
    return formatProxyNotice(notice, translate);
  }
  if (notice.kind === "image_tunnel_missing") {
    return {
      title: translate("notice.imageTunnel.title"),
      body: translate("notice.imageTunnel.body"),
      actionLabel: translate("notice.proxyUnavailable.openSettings"),
      toastType: "warning",
    };
  }

  const safeHost = sanitizeDisplayText(notice.hostName);
  if (notice.kind === "soop_interrupted") {
    return {
      title: translate("soop.interruptedTitle"),
      body: translate("soop.interrupted", { n: String(notice.waitingCount ?? 1) }),
      toastType: "error",
    };
  }
  if (notice.kind === "soop_storage_pending") {
    return { title: "SOOP", body: translate("soop.storagePending"), toastType: "warning" };
  }
  if (notice.kind === "soop_access") {
    return {
      title: translate("soop.accessTitle", { host: safeHost }),
      actionLabel: notice.roomId?.trim() ? translate("soop.locateRoom") : undefined,
      body: translate(notice.code === "soop_region" ? "soop.region"
        : notice.code === "soop_service" ? "soop.service"
        : notice.code === "soop_age" ? "soop.age"
        : notice.code === "soop_subscription" ? "soop.subscription"
        : notice.code === "soop_restricted" ? "soop.restricted"
        : notice.code === "soop_record_denied" ? "soop.recordDenied"
        : notice.code === "soop_watch_denied" ? "soop.watchDenied"
        : notice.code === "soop_room_password" ? "soop.roomError"
        : notice.code === "soop_room_password_invalid" ? "soop.roomWrongPassword" : "soop.loginError"),
      toastType: "warning",
    };
  }
  if (notice.kind === "view_failed") {
    const failure = formatViewFailure(notice.code, notice.detail, translate);
    const body = failure?.hint
      ? translate("notice.viewFailed.withHint", { host: safeHost, detail: failure.summary, hint: failure.hint })
      : failure?.summary
        ? translate("notice.viewFailed.body", { host: safeHost, detail: failure.summary })
        : translate("notice.viewFailed.bodyNoDetail", { host: safeHost });
    return { title: translate("notice.viewFailed.title"), body, toastType: "error" };
  }

  const key =
    notice.kind === "disk_full"
      ? "diskFull"
      : notice.kind === "disk_lost"
        ? "diskLost"
        : notice.kind === "credential_expired"
          ? "credentialExpired"
          : notice.kind === "quality_fallback"
            ? "qualityFallback"
            : notice.kind === "quality_above"
              ? "qualityAbove"
              : notice.kind === "quality_upgraded"
                ? "qualityUpgraded"
                : notice.kind === "quality_upgrade"
                  ? "qualityUpgradeLegacy"
                  : notice.kind;

  const rawDetail = sanitizeDisplayText((notice.detail ?? "").trim());
  let detail = rawDetail;
  if (notice.kind === "failed") {
    detail = recordingNoticeDetail(rawDetail, translate);
  } else if (notice.kind === "credential_expired") {
    const platform = rawDetail.toLowerCase();
    detail = KNOWN_PLATFORMS.has(platform) ? translate(`platformName.${platform}`) : rawDetail;
  } else if (
    notice.kind === "quality_fallback" ||
    notice.kind === "quality_above" ||
    notice.kind === "quality_upgraded"
  ) {
    detail = localizeQuality(rawDetail);
  }

  const title = translate(`notice.${key}.title`);
  const useNoDetailBody = notice.kind === "failed" && !detail;
  const expiredPlatform = notice.kind === "credential_expired" ? rawDetail.toLowerCase() : "";
  const bodyKey =
    notice.kind === "credential_expired" && KNOWN_PLATFORMS.has(expiredPlatform)
      ? expiredPlatform === "soop" ? (notice.waitingCount ? "soop.expiredRooms" : "soop.expired") : QR_PLATFORMS.has(expiredPlatform)
        ? "notice.credentialExpired.bodyQr"
        : "notice.credentialExpired.bodyCookie"
      : useNoDetailBody
        ? `notice.${key}.bodyNoDetail`
        : `notice.${key}.body`;
  const body = translate(bodyKey, {
    host: safeHost,
    platform: detail,
    ...(notice.waitingCount ? { n: String(notice.waitingCount) } : {}),
    detail,
  });
  const toastType: NoticeToastType =
    notice.kind === "started"
      ? "success"
      : notice.kind === "ended" ||
          notice.kind === "quality_fallback" ||
          notice.kind === "quality_above" ||
          notice.kind === "quality_upgraded" ||
          notice.kind === "quality_upgrade"
        ? "info"
        : notice.kind === "credential_expired"
          ? "warning"
          : "error";

  return { title, body, toastType };
}
