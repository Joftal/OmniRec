import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { AlertCircle, Lock, QrCode, RefreshCw } from "lucide-react";
import {
  bilibiliQrCancel,
  bilibiliQrPoll,
  bilibiliQrStart,
  bilibiliRefreshNow,
  credentialDelete,
  credentialSave,
  credentialsList,
  describeError,
  douyinRefreshNow,
  douyuQrCancel,
  douyuQrPoll,
  douyuQrStart,
  douyuRefreshNow,
  huyaQrCancel,
  huyaQrPoll,
  huyaQrStart,
  huyaRefreshNow,
  soopVerify,
  soopForget,
  isTauri,
  onAccountRefresh,
  onWindowVisibility,
  type CredentialInfo,
  type QrPoll,
  type QrTicket,
  type RefreshStatus,
} from "../../lib/ipc";
import { SoopAccountImpact, SoopSignIn } from "./SoopSignIn";
import { formatCountdown, useSecondsLeft } from "../../lib/countdown";
import { Button, Segmented, StatusBadge, cx } from "../../components/ui/Controls";
import { SearchField } from "../../components/arc/search-field/search-field";
import InlineEmpty from "../../components/ui/InlineEmpty";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import {
  PlatformBadge,
  getPlatformVisual,
  platformBrandStyle,
} from "../../components/ui/PlatformBadge";
import { sanitizeDisplayText } from "../../lib/describeError";
import { useNotify } from "../../lib/notify";
import { addBusyKey, removeBusyKey } from "../../lib/busySet";
import { useProxyRuntime } from "../../lib/proxy";

export type AccountFocusTarget = { platform: string; nonce: number };

function needsAttention(cred: CredentialInfo | undefined) {
  return cred?.status === "expired" ||
    cred?.refreshStatus.outcome === "suspended" ||
    (cred?.platform === "soop" && cred.refreshStatus.outcome === "failed");
}

type FilterKey = "all" | "connected" | "expired" | "disconnected";
type AuthTab = "qr" | "cookie";
type Platform = "bilibili" | "douyu" | "huya" | "douyin" | "soop";

type PlatformSpec = {
  id: Platform;
  supportsQr: boolean;
  hintKey: string;
  qrTitleKey?: string;
  qrHintKey?: string;
  autoRefreshOnKey: string;
  noRefreshKey: string;
  refreshNow: () => Promise<RefreshStatus>;
  qrStart?: () => Promise<QrTicket>;
  qrPoll?: (key: string) => Promise<QrPoll>;
  qrCancel?: (key: string) => Promise<void>;
};

const PLATFORM_SPECS: readonly PlatformSpec[] = [
  {
    id: "bilibili",
    supportsQr: true,
    hintKey: "account.bilibiliHint",
    qrTitleKey: "account.qrTitle",
    qrHintKey: "account.qrHint",
    autoRefreshOnKey: "account.autoRefreshOn",
    noRefreshKey: "account.autoRefreshOff",
    refreshNow: bilibiliRefreshNow,
    qrStart: bilibiliQrStart,
    qrPoll: bilibiliQrPoll,
    qrCancel: bilibiliQrCancel,
  },
  {
    id: "douyu",
    supportsQr: true,
    hintKey: "account.douyuHint",
    qrTitleKey: "account.qrTitleDouyu",
    qrHintKey: "account.qrHintDouyu",
    autoRefreshOnKey: "account.autoRefreshOnDouyu",
    noRefreshKey: "account.douyuNoRefresh",
    refreshNow: douyuRefreshNow,
    qrStart: douyuQrStart,
    qrPoll: douyuQrPoll,
    qrCancel: douyuQrCancel,
  },
  {
    id: "huya",
    supportsQr: true,
    hintKey: "account.huyaHint",
    qrTitleKey: "account.qrTitleHuya",
    qrHintKey: "account.qrHintHuya",
    autoRefreshOnKey: "account.autoRefreshOnHuya",
    noRefreshKey: "account.huyaNoRefresh",
    refreshNow: huyaRefreshNow,
    qrStart: huyaQrStart,
    qrPoll: huyaQrPoll,
    qrCancel: huyaQrCancel,
  },
  {
    id: "douyin",
    supportsQr: false,
    hintKey: "account.douyinHint",
    autoRefreshOnKey: "account.autoRefreshOnDouyin",
    noRefreshKey: "account.douyinNoRefresh",
    refreshNow: douyinRefreshNow,
  },
  {
    id: "soop",
    supportsQr: false,
    hintKey: "soop.hint",
    autoRefreshOnKey: "soop.remembered",
    noRefreshKey: "soop.notRemembered",
    refreshNow: soopVerify,
  },
];

const SPEC_MAP: Record<Platform, PlatformSpec> = Object.fromEntries(
  PLATFORM_SPECS.map((spec) => [spec.id, spec]),
) as Record<Platform, PlatformSpec>;

const REFRESH_OUTCOME_KEY: Record<string, string> = {
  never: "account.refreshOutcome.never",
  fresh: "account.refreshOutcome.fresh",
  refreshed: "account.refreshOutcome.refreshed",
  confirm_failed: "account.refreshOutcome.confirmFailed",
  failed: "account.refreshOutcome.failed",
  not_refreshable: "account.refreshOutcome.notRefreshable",
  discarded: "account.refreshOutcome.discarded",
  key_stale: "account.refreshOutcome.keyStale",
  unconfirmed: "account.refreshOutcome.unconfirmed",
};

type QrWaitReason = "proxy_unavailable" | "proxy_repair";
type ProxyPauseReason = "unavailable" | "repair";
type ProxyRuntimeSnapshot = ReturnType<typeof useProxyRuntime>;

type QrState = {
  platform: Platform;
  ticket: QrTicket;
  poll: QrPoll | null;
  error: string | null;
  /** 失效时刻（绝对毫秒）；每次轮询用服务端剩余秒数重新对齐。 */
  expiresAt: number;
  /** 代理阻断时暂停轮询；恢复后只在窗口可见、未过期且操作身份未变时续查。 */
  waitReason: QrWaitReason | null;
  waitRevision: number | null;
};

function errorCode(err: unknown): string | null {
  if (err && typeof err === "object" && "code" in err) {
    const code = (err as { code?: unknown }).code;
    return typeof code === "string" ? code : null;
  }
  return null;
}

function proxyWaitReasonFromError(err: unknown): QrWaitReason | null {
  const code = errorCode(err);
  if (code === "proxy_unavailable") return "proxy_unavailable";
  if (code === "proxy_config" || code === "proxy_restricted") return "proxy_repair";
  return null;
}

type AccountErrorContext = "qrStart" | "login";

/** 账号类错误按结构化 code 选择面向用户的 i18n 文案，不改写原始错误对象。 */
function accountErrorMessage(
  err: unknown,
  translate: (key: string) => string,
  context: AccountErrorContext,
): string {
  const code = errorCode(err);
  const proxyClass = Boolean(code && code.startsWith("proxy_"));
  if (code === "proxy_config") {
    return translate(context === "qrStart" ? "account.qrStartProxyRepair" : "account.proxyRepair");
  }
  if (code === "proxy_restricted") {
    return translate(
      context === "qrStart" ? "account.qrStartProxyRestricted" : "account.proxyRestricted",
    );
  }
  if (code === "proxy_unavailable") {
    return translate(
      context === "qrStart" ? "account.qrStartProxyUnavailable" : "account.proxyUnavailable",
    );
  }
  if (code === "proxy_stale" || code === "proxy_unknown") {
    return translate("account.proxyInterrupted");
  }
  if (code === "network") {
    return translate("account.networkRetry");
  }
  if (proxyClass) {
    return translate("account.proxyInterrupted");
  }
  return describeError(err);
}

function isProxyClassError(err: unknown): boolean {
  const code = errorCode(err);
  return Boolean(code && code.startsWith("proxy_"));
}

/** 账号用途在双路受阻、等待修复或目标受限时不发扫码轮询。 */
function accountProxyPause(
  runtime: ProxyRuntimeSnapshot,
  platform: Platform,
): ProxyPauseReason | null {
  if (!runtime) return null;
  if (!runtime.enabled) return null;
  const entry = (runtime.entries ?? []).find(
    (item) => item.platform === platform && item.purpose === "account",
  );
  if (entry?.state === "unavailable") return "unavailable";
  if (entry?.state === "config_error" || entry?.state === "restricted") return "repair";
  if (
    runtime.error === "storage" ||
    runtime.error === "unreadable" ||
    runtime.error === "invalid_scope"
  ) {
    return "repair";
  }
  if (runtime.error === "invalid_address" && (runtime.platforms ?? []).includes(platform)) {
    return "repair";
  }
  return null;
}

function isRefreshWarning(status: RefreshStatus): boolean {
  return (
    status.keyStale ||
    status.outcome === "failed" ||
    status.outcome === "confirm_failed" ||
    status.outcome === "not_refreshable" ||
    status.outcome === "discarded" ||
    status.outcome === "unconfirmed"
  );
}

export default function AccountSection({
  accountFocus = null,
  onAccountFocusHandled,
}: {
  accountFocus?: AccountFocusTarget | null;
  onAccountFocusHandled?: () => void;
} = {}) {
  const { t, i18n } = useTranslation();
  const notify = useNotify();
  const proxyRuntime = useProxyRuntime();
  const proxyRevision = proxyRuntime?.revision ?? null;

  const [items, setItems] = useState<CredentialInfo[] | null>(null);
  const [filter, setFilter] = useState<FilterKey>("all");
  const [query, setQuery] = useState("");

  // 登录/更新弹窗状态：modalOpen 与 modalPlatform 拆分，确保弹窗退场动画完整播放。
  const [modalOpen, setModalOpen] = useState(false);
  const [modalPlatform, setModalPlatform] = useState<Platform | null>(null);
  const [authTab, setAuthTab] = useState<AuthTab>("qr");
  const [draft, setDraft] = useState("");
  const [savingCookie, setSavingCookie] = useState(false);
  const [qrLoading, setQrLoading] = useState(false);
  const [qrStartError, setQrStartError] = useState<string | null>(null);
  const [qr, setQr] = useState<QrState | null>(null);

  // 单平台独立的检查与退出状态
  const [checkingPlatforms, setCheckingPlatforms] = useState<Record<string, boolean>>({});
  const [checkingAll, setCheckingAll] = useState(false);
  const [loggingOut, setLoggingOut] = useState<Set<Platform>>(() => new Set());
  const [confirming, setConfirming] = useState<Platform | null>(null);
  const handledAccountFocusRef = useRef<string | null>(null);
  const [highlightAccount, setHighlightAccount] = useState<AccountFocusTarget | null>(null);
  const accountFocusKey = accountFocus ? `${accountFocus.platform}:${accountFocus.nonce}` : null;

  /** 每次打开/关闭/刷新二维码或组件卸载递增，丢弃迟到的 generate/poll 响应。 */
  const qrSeq = useRef(0);
  const cookieSeq = useRef(0);
  /** 记录已通知后端取消过的二维码，避免重复 IPC。 */
  const cancelledKeysRef = useRef<Set<string>>(new Set());
  const activeTicket = useRef<{ platform: Platform; key: string } | null>(null);
  const checkingSetRef = useRef<Set<Platform>>(new Set());
  const checkingAllRef = useRef(false);
  const proxyRevisionRef = useRef<number | null>(null);
  proxyRevisionRef.current = proxyRevision;

  // 组件卸载时递增 qrSeq，使仍在途的 qrStart() 返回后自动释放后端 session 并丢弃状态更新。
  useEffect(() => {
    return () => {
      qrSeq.current += 1;
      cookieSeq.current += 1;
    };
  }, []);

  const load = useCallback(async () => {
    if (!isTauri()) return;
    try {
      setItems(await credentialsList());
    } catch (err) {
      notify.error(err);
    }
  }, [notify]);

  useEffect(() => {
    void load();
  }, [load]);

  // 续期检查可能耗时十几秒，且可能发生在设置页之外。后端写完状态后发事件，前端据此重拉。
  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    let unlisten: (() => void) | null = null;
    void onAccountRefresh(() => {
      if (!disposed) void load();
    }).then((fn) => {
      if (disposed) fn();
      else unlisten = fn;
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [load]);

  const credMap = useMemo(() => {
    const map = new Map<string, CredentialInfo>();
    for (const item of items ?? []) {
      map.set(item.platform, item);
    }
    return map;
  }, [items]);

  const refreshOutcomeLabel = useCallback(
    (status: RefreshStatus) => {
      if (status.keyStale) return t("account.refreshOutcome.keyStale");
      return t(REFRESH_OUTCOME_KEY[status.outcome] ?? "account.refreshOutcome.failed");
    },
    [t],
  );

  const refreshTime = useCallback(
    (value: number) =>
      new Date(value * 1000).toLocaleString(i18n.resolvedLanguage ?? undefined, {
        month: "2-digit",
        day: "2-digit",
        hour: "2-digit",
        minute: "2-digit",
        hour12: false,
      }),
    [i18n.resolvedLanguage],
  );

  const cancelPlatformQr = useCallback((platform: Platform | undefined, key: string | undefined) => {
    if (!platform || !key) return;
    const cancel = SPEC_MAP[platform]?.qrCancel;
    if (!cancel) return;
    const identity = `${platform}:${key}`;
    if (cancelledKeysRef.current.has(identity)) return;
    cancelledKeysRef.current.add(identity);
    void cancel(key).catch(() => {});
  }, []);

  const stopQr = useCallback(() => {
    qrSeq.current += 1;
    const ticket = activeTicket.current;
    activeTicket.current = null;
    if (ticket) cancelPlatformQr(ticket.platform, ticket.key);
    setQr(null);
    setQrStartError(null);
    setQrLoading(false);
  }, [cancelPlatformQr]);

  const startQr = useCallback(
    async (platform: Platform) => {
      const spec = SPEC_MAP[platform];
      if (!spec?.qrStart) return;
      const seq = ++qrSeq.current;
      const prior = activeTicket.current;
      activeTicket.current = null;
      if (prior) cancelPlatformQr(prior.platform, prior.key);
      setQr(null);
      setQrStartError(null);
      setQrLoading(true);
      try {
        const ticket = await spec.qrStart();
        if (seq !== qrSeq.current) {
          cancelPlatformQr(platform, ticket.qrcodeKey);
          return;
        }
        cancelledKeysRef.current.delete(`${platform}:${ticket.qrcodeKey}`);
        activeTicket.current = { platform, key: ticket.qrcodeKey };
        setQr({
          platform,
          ticket,
          poll: null,
          error: null,
          expiresAt: Date.now() + Math.max(1, ticket.expiresIn) * 1000,
          waitReason: null,
          waitRevision: null,
        });
      } catch (err) {
        if (seq === qrSeq.current) {
          // 首次未取得二维码就没有可继续轮询的票据：清空扫码态，仅保留可读错误与手动重试入口。
          activeTicket.current = null;
          setQr(null);
          const message = accountErrorMessage(err, t, "qrStart");
          setQrStartError(message);
          // 代理类错误已由弹窗内行内提示说明修复方式，避免再弹重复 Toast。
          if (!isProxyClassError(err)) notify.error(message);
        }
      } finally {
        if (seq === qrSeq.current) setQrLoading(false);
      }
    },
    [cancelPlatformQr, notify, t],
  );

  const openAuthModal = useCallback(
    (platform: Platform, preferredTab?: AuthTab) => {
      const spec = SPEC_MAP[platform];
      const nextTab: AuthTab =
        preferredTab && (preferredTab === "cookie" || spec.supportsQr)
          ? preferredTab
          : spec.supportsQr
            ? "qr"
            : "cookie";
      setConfirming(null);
      setModalPlatform(platform);
      setModalOpen(true);
      cookieSeq.current += 1;
      setSavingCookie(false);
      setAuthTab(nextTab);
      setDraft("");
      if (nextTab === "qr" && spec.supportsQr) {
        void startQr(platform);
      } else {
        stopQr();
      }
    },
    [startQr, stopQr],
  );

  const closeAuthModal = useCallback(() => {
    cookieSeq.current += 1;
    stopQr();
    setModalOpen(false);
    setDraft("");
    setSavingCookie(false);
  }, [stopQr]);

  const switchAuthTab = useCallback(
    (nextTab: AuthTab) => {
      if (!modalPlatform || nextTab === authTab) return;
      const spec = SPEC_MAP[modalPlatform];
      if (nextTab === "qr" && !spec.supportsQr) return;
      cookieSeq.current += 1;
      setSavingCookie(false);
      setAuthTab(nextTab);
      if (nextTab === "qr") {
        void startQr(modalPlatform);
      } else {
        stopQr();
      }
    },
    [authTab, modalPlatform, startQr, stopQr],
  );

  const checkRefresh = useCallback(
    async (platform: Platform, silent = false) => {
      if (checkingAllRef.current || checkingSetRef.current.has(platform)) return;
      checkingSetRef.current.add(platform);
      setCheckingPlatforms((prev) => ({ ...prev, [platform]: true }));
      try {
        const status = await SPEC_MAP[platform].refreshNow();
        await load();
        if (!silent) {
          const msg = t("account.refreshDone", { result: refreshOutcomeLabel(status) });
          if (isRefreshWarning(status)) notify.warning(msg);
          else notify.success(msg);
        }
      } catch (err) {
        if (!silent) notify.error(accountErrorMessage(err, t, "login"));
        await load();
      } finally {
        checkingSetRef.current.delete(platform);
        setCheckingPlatforms((prev) => {
          const next = { ...prev };
          delete next[platform];
          return next;
        });
      }
    },
    [load, notify, refreshOutcomeLabel, t],
  );

  const checkAllRefreshable = useCallback(async () => {
    if (checkingAllRef.current || checkingSetRef.current.size > 0) return;
    const targets = PLATFORM_SPECS.filter((spec) => {
      const cred = credMap.get(spec.id);
      return Boolean(cred && cred.status !== "expired");
    });
    if (targets.length === 0) return;

    checkingAllRef.current = true;
    setCheckingAll(true);
    let failed = 0;
    try {
      for (const spec of targets) {
        checkingSetRef.current.add(spec.id);
        setCheckingPlatforms((prev) => ({ ...prev, [spec.id]: true }));
        try {
          const status = await spec.refreshNow();
          if (isRefreshWarning(status)) failed += 1;
        } catch {
          failed += 1;
        } finally {
          checkingSetRef.current.delete(spec.id);
          setCheckingPlatforms((prev) => {
            const next = { ...prev };
            delete next[spec.id];
            return next;
          });
        }
      }
      await load();
      if (failed > 0) {
        notify.warning(t("account.checkAllPartial", { ok: targets.length - failed, failed }));
      } else {
        notify.success(t("account.checkAllDone", { count: targets.length }));
      }
    } finally {
      checkingAllRef.current = false;
      setCheckingAll(false);
    }
  }, [credMap, load, notify, t]);

  const saveCookie = useCallback(
    async (platform: Platform) => {
      const seq = ++cookieSeq.current;
      setSavingCookie(true);
      try {
        const saved = await credentialSave(platform, draft);
        if (cookieSeq.current !== seq) {
          await load();
          return;
        }
        closeAuthModal();
        notify.success(t("account.savedAs", { name: saved.accountName }));
        await load();
      } catch (err) {
        if (cookieSeq.current === seq) notify.error(accountErrorMessage(err, t, "login"));
      } finally {
        if (cookieSeq.current === seq) setSavingCookie(false);
      }
    },
    [closeAuthModal, draft, load, notify, t],
  );

  const logout = useCallback(
    async (platform: Platform) => {
      if (confirming !== platform) {
        setConfirming(platform);
        return;
      }
      setLoggingOut((prev) => addBusyKey(prev, platform));
      setConfirming(null);
      try {
        await credentialDelete(platform);
        notify.success(t("account.loggedOut"));
        await load();
      } catch (err) {
        notify.error(accountErrorMessage(err, t, "login"));
      } finally {
        setLoggingOut((prev) => removeBusyKey(prev, platform));
      }
    },
    [confirming, load, notify, t],
  );

  // 关闭到托盘后 WebView 不会卸载；隐藏期间暂停扫码轮询，避免空跑网络请求。
  const [windowVisible, setWindowVisible] = useState(true);
  useEffect(() => {
    let alive = true;
    let unlisten: (() => void) | undefined;
    void onWindowVisibility((visible) => {
      if (alive) setWindowVisible(visible);
    })
      .then((fn) => {
        if (alive) unlisten = fn;
        else fn();
      })
      .catch(() => {});
    return () => {
      alive = false;
      unlisten?.();
    };
  }, []);

  // 组件卸载、关闭弹窗或切换二维码时，通知后端释放需要显式取消的扫码 session（如虎牙）。
  useEffect(() => {
    if (!qr) return;
    const platform = qr.platform;
    const key = qr.ticket.qrcodeKey;
    return () => {
      cancelPlatformQr(platform, key);
    };
  }, [cancelPlatformQr, qr?.platform, qr?.ticket.qrcodeKey]);

  const qrState = qr?.poll?.state ?? "pending";
  // 等待期间保留原轮询状态和倒计时，仅暂停定时器；结果不明（error）直接停表等用户重新扫码。
  const proxyPause = qr ? accountProxyPause(proxyRuntime, qr.platform) : null;
  const counting = Boolean(qr) && (qrState === "pending" || qrState === "scanned");
  const secondsLeft = useSecondsLeft(counting ? qr?.expiresAt : null);
  const effectiveWaitReason: QrWaitReason | null = !counting
    ? null
    : proxyPause === "unavailable"
      ? "proxy_unavailable"
      : proxyPause === "repair"
        ? "proxy_repair"
        : (qr?.waitReason ?? null);
  const proxyWaiting = Boolean(effectiveWaitReason);
  const activeOperation =
    Boolean(qr) &&
    activeTicket.current?.platform === qr?.platform &&
    activeTicket.current?.key === qr?.ticket.qrcodeKey;
  const waitMessage =
    effectiveWaitReason === "proxy_unavailable"
      ? t("account.qrPausedUnavailable")
      : t("account.qrPausedRepair");
  const qrMessage =
    qrStartError ??
    (proxyWaiting
      ? waitMessage
      : (qr?.error ??
        (qr ? (qr.poll ? sanitizeDisplayText(qr.poll.message) : t("account.qrWaiting")) : t("account.qrWaiting"))));

  // 本地先到点就先判失效，并释放后端扫码 session。
  useEffect(() => {
    if (!qr || !counting) return;
    const expired =
      (secondsLeft !== null && secondsLeft <= 0) ||
      (windowVisible && Date.now() >= qr.expiresAt);
    if (!expired) return;
    cancelPlatformQr(qr.platform, qr.ticket.qrcodeKey);
    setQr((current) =>
      current &&
      current.platform === qr.platform &&
      current.ticket.qrcodeKey === qr.ticket.qrcodeKey &&
      !current.poll?.state?.startsWith("expired")
        ? {
            ...current,
            poll: {
              state: "expired",
              message: t("account.qrExpired"),
              expiresIn: 0,
              credential: null,
            },
            error: null,
            waitReason: null,
            waitRevision: null,
          }
        : current,
    );
  }, [cancelPlatformQr, counting, qr, secondsLeft, t, windowVisible]);

  // 恢复查询前核对：窗口可见、二维码未过期、操作身份仍是当前票据，且代理状态已更新。
  useEffect(() => {
    if (!qr || !counting || !qr.waitReason) return;
    if (!windowVisible || proxyPause) return;
    if (Date.now() >= qr.expiresAt) return;
    if (secondsLeft !== null && secondsLeft <= 0) return;
    if (!activeOperation) return;
    if (proxyRevision === null || qr.waitRevision === proxyRevision) return;
    setQr((current) =>
      current &&
      current.platform === qr.platform &&
      current.ticket.qrcodeKey === qr.ticket.qrcodeKey &&
      current.waitReason
        ? { ...current, waitReason: null, waitRevision: null }
        : current,
    );
  }, [
    activeOperation,
    counting,
    proxyPause,
    proxyRevision,
    qr,
    secondsLeft,
    windowVisible,
  ]);

  // 扫码期间每 1.6 秒轮询一次；隐藏窗口、双路受阻/等待修复或终态时停表。
  const qrPollingActive =
    counting &&
    windowVisible &&
    !proxyWaiting &&
    activeOperation &&
    (secondsLeft === null || secondsLeft > 0) &&
    (!qr || Date.now() < qr.expiresAt);
  useEffect(() => {
    if (!qrPollingActive || !qr) return;
    const pollFn = SPEC_MAP[qr.platform]?.qrPoll;
    if (!pollFn) return;
    const activePlatform = qr.platform;
    const activeKey = qr.ticket.qrcodeKey;

    let cancelled = false;
    let inFlight = false;
    const timer = window.setInterval(async () => {
      if (cancelled || inFlight) return;
      if (
        activeTicket.current?.platform !== activePlatform ||
        activeTicket.current?.key !== activeKey
      ) {
        return;
      }
      inFlight = true;
      const sentRevision = proxyRevisionRef.current;
      try {
        const poll = await pollFn(activeKey);
        if (cancelled) return;
        setQr((current) =>
          current && current.platform === activePlatform && current.ticket.qrcodeKey === activeKey
            ? {
                ...current,
                poll,
                error: null,
                waitReason: null,
                waitRevision: null,
                expiresAt:
                  poll.expiresIn > 0
                    ? Date.now() + poll.expiresIn * 1000
                    : current.expiresAt,
              }
            : current,
        );
        if (poll.state === "confirmed") {
          window.clearInterval(timer);
          // 已在后端完成消费，按 platform:key 标记避免关闭弹窗时发多余的 cancel IPC。
          cancelledKeysRef.current.add(`${activePlatform}:${activeKey}`);
          notify.success(sanitizeDisplayText(poll.message));
          closeAuthModal();
          await load();
        }
      } catch (err) {
        if (cancelled) return;
        const pauseReason = proxyWaitReasonFromError(err);
        setQr((current) => {
          if (
            !current ||
            current.platform !== activePlatform ||
            current.ticket.qrcodeKey !== activeKey
          ) {
            return current;
          }
          if (pauseReason) {
            return {
              ...current,
              error: null,
              waitReason: pauseReason,
              waitRevision: sentRevision,
            };
          }
          return { ...current, error: accountErrorMessage(err, t, "login") };
        });
      } finally {
        inFlight = false;
      }
    }, 1600);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [
    activeOperation,
    closeAuthModal,
    load,
    notify,
    qr?.platform,
    qr?.ticket.qrcodeKey,
    qrPollingActive,
    t,
  ]);

  // 统计数量与筛选列表
  const stats = useMemo(() => {
    let connected = 0;
    let expired = 0;
    let strictlyExpired = 0;
    let disconnected = 0;
    let refreshable = 0;
    let checkable = 0;
    for (const spec of PLATFORM_SPECS) {
      const cred = credMap.get(spec.id);
      if (!cred) {
        disconnected += 1;
      } else {
        if (cred.status !== "expired") checkable += 1;
        if (cred.status === "expired") strictlyExpired += 1;
        if (needsAttention(cred)) {
          expired += 1;
        } else {
          connected += 1;
          if (cred.refreshable) refreshable += 1;
        }
      }
    }
    return {
      total: PLATFORM_SPECS.length,
      connected,
      expired,
      strictlyExpired,
      disconnected,
      refreshable,
      checkable,
    };
  }, [credMap]);

  // 如果当前停在「需处理」筛选而所有失效项已被修复，自动回到「全部」。
  useEffect(() => {
    if (filter === "expired" && stats.expired === 0) {
      setFilter("all");
    }
  }, [filter, stats.expired]);

  // 统一网格：失效项置顶，其次已登录，未登录平台垫底；组内保持平台固定顺序，避免列表跳动。
  const visibleSpecs = useMemo(() => {
    const q = query.trim().toLowerCase();
    const matched = PLATFORM_SPECS.filter((spec) => {
      const cred = credMap.get(spec.id);
      const isExpired = needsAttention(cred);
      const isConnected = Boolean(cred) && !isExpired;

      if (filter === "connected" && !isConnected) return false;
      if (filter === "expired" && !isExpired) return false;
      if (filter === "disconnected" && cred) return false;

      if (!q) return true;
      const localized = t("platformName." + spec.id, { defaultValue: spec.id });
      const keywords = getPlatformVisual(spec.id).keywords;
      const haystack = [localized, spec.id, keywords, cred?.accountName ?? ""]
        .join(" ")
        .toLowerCase();
      return haystack.includes(q);
    });

    const rank = (spec: PlatformSpec) => {
      const cred = credMap.get(spec.id);
      if (!cred) return 2;
      return needsAttention(cred) ? 0 : 1;
    };
    return [...matched].sort((a, b) => rank(a) - rank(b));
  }, [credMap, filter, query, t]);

  // 定向只消费一次：等平台卡片就绪后滚动并把焦点移到目标卡片，不筛选、不打开登录弹窗、不发登录请求。
  useEffect(() => {
    if (!accountFocus || !accountFocusKey) return;
    if (handledAccountFocusRef.current === accountFocusKey) return;
    if (items === null) return;
    handledAccountFocusRef.current = accountFocusKey;
    const rawPlatform = accountFocus.platform.trim();
    const platform = PLATFORM_SPECS.find((spec) => spec.id === rawPlatform)?.id ?? null;
    if (!platform) {
      setHighlightAccount(null);
      onAccountFocusHandled?.();
      return;
    }
    setHighlightAccount({ platform, nonce: accountFocus.nonce });
    onAccountFocusHandled?.();
  }, [accountFocus, accountFocusKey, items, onAccountFocusHandled]);

  // 高亮沿用设置页搜索定位的 ring-2 ring-accent 与 1600ms 时序；父级清空定向不会打断本次提示。
  useEffect(() => {
    if (!highlightAccount) return;
    const node = document.getElementById(`account-platform-${highlightAccount.platform}`);
    if (!node) {
      setHighlightAccount(null);
      return;
    }
    node.focus({ preventScroll: true });
    node.scrollIntoView({ block: "center", behavior: "smooth" });
    const timer = window.setTimeout(() => {
      setHighlightAccount((current) =>
        current && current.nonce === highlightAccount.nonce ? null : current,
      );
    }, 1600);
    return () => window.clearTimeout(timer);
  }, [highlightAccount]);

  if (!isTauri()) return null;

  const modalSpec = modalPlatform ? SPEC_MAP[modalPlatform] : null;
  const modalCred = modalPlatform ? credMap.get(modalPlatform) : undefined;
  const modalPlatformName = modalPlatform
    ? t("platformName." + modalPlatform, { defaultValue: modalPlatform })
    : "";

  const filterOptions: Array<{ key: FilterKey; label: string; count: number; warn?: boolean }> = [
    { key: "all", label: t("account.filterAll"), count: stats.total },
    { key: "connected", label: t("account.connected"), count: stats.connected },
    ...(stats.expired > 0
      ? [{ key: "expired" as const, label: t("account.filterExpired"), count: stats.expired, warn: true }]
      : []),
    { key: "disconnected", label: t("account.notConnected"), count: stats.disconnected },
  ];

  return (
    <div id="set-account" className="space-y-4">
      {/* 1. 顶部状态总览 + 一键检查 */}
      <div className="flex flex-wrap items-center justify-between gap-3 rounded-panel border border-line bg-surface px-4 py-3 shadow-[var(--shadow-card)]">
        <div className="flex flex-wrap items-center gap-3 text-body text-ink-soft">
          <span>
            {t("account.connected")}{" "}
            <strong className="font-semibold tabular-nums text-ink">{stats.connected}</strong>
            <span className="text-faint"> / {stats.total}</span>
          </span>

          {stats.expired > 0 ? (
            <>
              <span className="h-3.5 w-px bg-line" aria-hidden />
              <button
                type="button"
                onClick={() => setFilter("expired")}
                className="focus-ring rounded font-medium text-warn hover:underline"
              >
                {stats.strictlyExpired === stats.expired
                  ? t("account.summaryExpired", { count: stats.expired })
                  : t("account.summaryAttention", { count: stats.expired })}
              </button>
            </>
          ) : null}

          <span className="h-3.5 w-px bg-line" aria-hidden />
          <span className="text-muted">
            {t("account.notConnected")}{" "}
            <strong className="font-semibold tabular-nums text-ink-soft">
              {stats.disconnected}
            </strong>
          </span>
        </div>

        <Button
          size="sm"
          variant="secondary"
          loading={checkingAll}
          loadingLabel={t("account.checkingAll")}
          disabled={Object.keys(checkingPlatforms).length > 0 || stats.checkable === 0 || items === null}
          onClick={() => void checkAllRefreshable()}
        >
          <RefreshCw className="h-3.5 w-3.5" />
          <span>{t("account.checkAll")}</span>
        </Button>
      </div>

      {/* 2. 筛选分段 + 实时搜索 */}
      <div className="flex flex-wrap items-center justify-between gap-2.5">
        <Segmented
          ariaLabel={t("account.filterLabel")}
          value={filter}
          onChange={setFilter}
          items={filterOptions.map((opt) => ({
            key: opt.key,
            label: opt.label,
            badge: { text: opt.count, warn: opt.warn },
          }))}
        />

        <div className="w-full sm:w-[268px]">
          <SearchField
            label={t("account.searchPlaceholder")}
            hideLabel
            value={query}
            onValueChange={setQuery}
            placeholder={t("account.searchPlaceholder")}
            clearLabel={t("account.clearSearch")}
            spellCheck={false}
            rootClassName="w-full"
          />
        </div>
      </div>

      {/* 3. 主内容：加载态 / 空筛选态 / 统一平台网格 */}
      {items === null ? (
        <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
          {[0, 1].map((idx) => (
            <div
              key={idx}
              className="h-[168px] animate-pulse rounded-panel border border-line bg-surface/70"
            />
          ))}
        </div>
      ) : visibleSpecs.length === 0 ? (
        <div className="rounded-panel border border-dashed border-line-strong bg-surface">
          <InlineEmpty icon="search" title={t("account.emptySearch")} />
        </div>
      ) : (
        <section className="space-y-2.5">
          <div className="flex flex-wrap items-center justify-between gap-2 px-0.5">
            <h3 className="text-meta font-semibold uppercase tracking-[0.08em] text-faint">
              {t("account.sectionAccounts", { count: visibleSpecs.length })}
            </h3>
            <span className="text-caption text-faint">{t("account.singleAccountHint")}</span>
          </div>

          <div className="grid grid-cols-1 items-stretch gap-2.5 sm:grid-cols-2">
            {visibleSpecs.map((spec) => {
              const item = credMap.get(spec.id);
              const name = t("platformName." + spec.id, { defaultValue: spec.id });
              const highlighted = highlightAccount?.platform === spec.id;
              const cardFocusProps = {
                id: `account-platform-${spec.id}`,
                "data-account-platform": spec.id,
                tabIndex: -1,
                "aria-label": name,
              } as const;

              if (!item) {
                const hint = t(spec.hintKey);
                return (
                  <article
                    key={spec.id}
                    {...cardFocusProps}
                    style={platformBrandStyle(spec.id)}
                    className={cx(
                      "platform-tile flex h-full flex-col rounded-panel border border-line bg-surface p-3.5 shadow-[var(--shadow-card)] transition-all hover:-translate-y-px hover:border-line-strong",
                      highlighted && "ring-2 ring-accent",
                    )}
                  >
                    <div className="flex items-center gap-2.5">
                      <PlatformBadge platform={spec.id} size="sm" />
                      <div className="flex min-w-0 flex-1 items-center gap-1.5">
                        <span className="shrink-0 text-strong font-semibold text-ink">{name}</span>
                        <StatusBadge size="sm">
                          {spec.id === "soop" ? t("soop.method") : spec.supportsQr ? t("account.methodQr") : t("account.methodCookie")}
                        </StatusBadge>
                      </div>
                      <StatusBadge size="sm">{t("account.notConnected")}</StatusBadge>
                    </div>

                    <p
                      className="mt-2.5 line-clamp-2 min-w-0 text-caption leading-4 text-faint"
                      title={hint}
                    >
                      {hint}
                    </p>

                    <div className="mt-auto">
                      <div className="mt-3 flex items-center justify-between gap-2 border-t border-line/70 pt-2.5">
                        <span className="truncate text-meta text-faint">
                          {spec.supportsQr
                            ? t("account.catalogFooterQr")
                            : spec.id === "soop" ? t("soop.method") : t("account.catalogFooterCookie")}
                        </span>
                        <Button
                          size="sm"
                          variant="secondary"
                          className="shrink-0"
                          onClick={() => openAuthModal(spec.id)}
                        >
                          {t("account.signInAction")}
                        </Button>
                      </div>
                    </div>
                  </article>
                );
              }

              const expired = item.status === "expired";
              const isChecking = Boolean(checkingPlatforms[spec.id]);
              const isLoggingOut = loggingOut.has(spec.id);
              const suspended = item.refreshStatus.outcome === "suspended";
              const checkingSoop = spec.id === "soop" && item.refreshStatus.outcome === "checking";
              const statusWarn = isRefreshWarning(item.refreshStatus);
              const hasRefreshWarn = statusWarn && Boolean(item.refreshStatus.message);

              const autoRefreshDesc = expired
                ? t(spec.id === "soop" ? "soop.expired" : spec.supportsQr ? "account.expiredHintQr" : "account.expiredHintCookie")
                : item.refreshable
                  ? t(spec.autoRefreshOnKey)
                  : t(spec.noRefreshKey);

              const checkSummary =
                (item.refreshable || spec.id === "soop") && !expired
                  ? item.refreshStatus.checkedAt > 0
                    ? t("account.refreshChecked", {
                        time: refreshTime(item.refreshStatus.checkedAt),
                        result: refreshOutcomeLabel(item.refreshStatus),
                      })
                    : t("account.refreshNever")
                  : null;

              const metaWarn = expired || suspended || statusWarn;
              const showLastRotated =
                item.refreshable &&
                !expired &&
                !hasRefreshWarn &&
                item.refreshStatus.lastRefreshedAt > 0 &&
                item.refreshStatus.outcome !== "refreshed";

              return (
                <article
                  key={spec.id}
                  {...cardFocusProps}
                  style={platformBrandStyle(spec.id)}
                  className={cx(
                    "platform-tile flex h-full flex-col rounded-panel border p-3.5 shadow-[var(--shadow-card)] transition-all hover:-translate-y-px",
                    expired
                      ? "border-warn/40 bg-warn/[0.035]"
                      : "border-line bg-surface hover:border-line-strong",
                    highlighted && "ring-2 ring-accent",
                  )}
                >
                  <div className="flex items-center gap-2.5">
                    <PlatformBadge platform={spec.id} size="sm" />
                    <div className="flex min-w-0 flex-1 items-center gap-x-2">
                      <span className="shrink-0 text-strong font-semibold text-ink">{name}</span>
                      <span className="truncate text-body font-medium text-ink-soft">
                        {item.accountName || t("account.connected")}
                      </span>
                    </div>
                    <StatusBadge tone={expired || suspended ? "warn" : "ok"} size="sm">
                      {suspended ? t("account.suspended") : checkingSoop ? t("soop.checking") : expired ? t("account.expired") : t("account.connected")}
                    </StatusBadge>
                  </div>

                  <div className="mt-2.5 min-w-0">
                    <p
                      className={cx(
                        "truncate text-caption leading-4",
                        metaWarn ? "text-warn" : "text-faint",
                      )}
                      title={suspended ? t("account.suspendedHint") : checkSummary ? `${checkSummary}\n${autoRefreshDesc}` : autoRefreshDesc}
                    >
                      {suspended ? t("account.suspendedHint") : checkingSoop ? t("soop.checking") : checkSummary ?? autoRefreshDesc}
                    </p>

                    {hasRefreshWarn ? (() => {
                      const safeRefreshMsg = sanitizeDisplayText(item.refreshStatus.message ?? "");
                      return (
                        <p
                          className="mt-0.5 truncate text-meta leading-4 text-warn"
                          title={safeRefreshMsg || undefined}
                        >
                          {safeRefreshMsg}
                        </p>
                      );
                    })() : showLastRotated ? (
                      <p className="mt-0.5 truncate text-meta leading-4 text-faint">
                        {t("account.refreshLastRotated", {
                          time: refreshTime(item.refreshStatus.lastRefreshedAt),
                        })}
                      </p>
                    ) : null}
                  </div>

                  <div className="mt-auto">
                    {spec.id === "soop" && confirming === "soop" && <SoopAccountImpact/>}
                    <div className="mt-3 flex flex-wrap items-center justify-between gap-2 border-t border-line/70 pt-2.5">
                      <span className="truncate font-mono text-meta tabular-nums text-faint">
                        {spec.id === "soop" ? item.refreshable && (
                          <Button variant="ghost" size="sm" disabled={isChecking || isLoggingOut}
                            onClick={() => void soopForget().then(load).catch(err => notify.error(describeError(err)))}>
                            {t("soop.forget")}
                          </Button>
                        ) : t("account.cookieCount", { n: item.cookieNames.length })}
                      </span>
                      <div className="flex shrink-0 items-center gap-1">
                        {expired ? (
                          <Button
                            size="sm"
                            variant="secondary"
                            className="border-warn/40 bg-warn/12 text-warn hover:bg-warn/20"
                            disabled={isLoggingOut}
                            onClick={() => openAuthModal(spec.id)}
                          >
                            {t(spec.id === "soop" || spec.supportsQr ? "account.relogin" : "account.updateCookie")}
                          </Button>
                        ) : (
                          <>
                            <Button
                              size="sm"
                              variant="secondary"
                              loading={isChecking}
                              loadingLabel={t("account.refreshChecking")}
                              disabled={checkingAll || isLoggingOut}
                              onClick={() => void checkRefresh(spec.id)}
                            >
                              {t("account.checkShort")}
                            </Button>
                            <Button
                              size="sm"
                              variant="ghost"
                              disabled={isLoggingOut}
                              onClick={() => openAuthModal(spec.id)}
                            >
                              {t(spec.id === "soop" ? "soop.change" : "account.updateShort")}
                            </Button>
                          </>
                        )}
                        <Button
                          size="sm"
                          variant="ghost"
                          loading={isLoggingOut}
                          loadingLabel={t("account.loggingOut")}
                          disabled={isLoggingOut}
                          className={
                            confirming === spec.id
                              ? "text-rec hover:bg-rec/10 hover:text-rec"
                              : "hover:text-rec"
                          }
                          onClick={() => void logout(spec.id)}
                          onBlur={() =>
                            setConfirming((current) => (current === spec.id ? null : current))
                          }
                        >
                          {confirming === spec.id
                            ? t("account.confirmLogout")
                            : t("account.logoutShort")}
                        </Button>
                      </div>
                    </div>
                  </div>
                </article>
              );
            })}
          </div>
        </section>
      )}

      {/* 4. 独立登录 / 更新凭据弹窗 */}
      <Dialog
        open={modalOpen && Boolean(modalPlatform)}
        onOpenChange={(open) => {
          if (!open) closeAuthModal();
        }}
      >
        {modalSpec && modalPlatform ? (
          <DialogContent
            size="sm"
            title={
              modalCred
                ? t("account.modalUpdateTitle", { name: modalPlatformName })
                : t("account.modalSignInTitle", { name: modalPlatformName })
            }
            description={t(modalSpec.hintKey)}
          >
            <div className="space-y-4">
              {/* 平台标识条 */}
              <div className="flex items-center gap-2.5 rounded-panel border border-line bg-canvas px-3 py-2">
                <PlatformBadge platform={modalPlatform} size="sm" />
                <div className="min-w-0 flex-1">
                  <div className="text-body font-semibold text-ink">{modalPlatformName}</div>
                  <div className="truncate text-caption text-faint">
                    {modalCred?.accountName
                      ? t("account.modalCurrentUser", { name: modalCred.accountName })
                      : t(modalPlatform === "soop" ? "soop.method" : "account.cookieHint")}
                  </div>
                </div>
              </div>

              {/* 认证方式切换（支持扫码的平台显示双 Tab） */}
              {modalSpec.supportsQr ? (
                <Segmented
                  fullWidth
                  ariaLabel={t("account.authMethod")}
                  value={authTab}
                  onChange={switchAuthTab}
                  items={[
                    {
                      key: "qr",
                      label: t("account.tabQr"),
                      icon: <QrCode className="h-3.5 w-3.5" />,
                    },
                    {
                      key: "cookie",
                      label: t("account.tabCookie"),
                      icon: <Lock className="h-3.5 w-3.5" />,
                    },
                  ]}
                />
              ) : null}

              {/* 扫码面板 */}
              {modalPlatform === "soop" ? (
                <SoopSignIn current={modalCred?.uid} close={closeAuthModal} onSuccess={(saved) => {
                  closeAuthModal();
                  notify.success(t("account.savedAs", { name: saved.accountName }));
                  void load();
                }} />
              ) : authTab === "qr" && modalSpec.supportsQr ? (
                <div className="flex flex-col items-center gap-3 py-1 text-center">
                  <div className="flex h-[168px] w-[168px] items-center justify-center overflow-hidden rounded-hero border border-line bg-white p-2.5 shadow-[var(--shadow-qr)]">
                    {qr && qr.platform === modalPlatform ? (
                      <div
                        className={cx(
                          "h-full w-full transition-opacity [&_svg]:h-full [&_svg]:w-full",
                          (qrState === "expired" || qrState === "error") && "opacity-35",
                        )}
                        // SVG 由本地 qrcode 库生成，不含外部输入。
                        dangerouslySetInnerHTML={{ __html: qr.ticket.svg }}
                      />
                    ) : qrStartError ? (
                      <AlertCircle className="h-7 w-7 text-rec" />
                    ) : (
                      <RefreshCw
                        className={cx("h-6 w-6 text-faint", qrLoading && "animate-spin")}
                      />
                    )}
                  </div>

                  <div className="space-y-1.5">
                    <p
                      className={cx(
                        "text-body font-medium",
                        proxyWaiting
                          ? "text-warn"
                          : qrState === "scanned"
                            ? "text-accent-text"
                            : qrStartError || qrState === "expired" || qrState === "error" || qr?.error
                              ? "text-rec"
                              : "text-ink",
                      )}
                    >
                      {qrLoading
                        ? t("account.qrWaiting")
                        : qrStartError || proxyWaiting || qr?.poll || qr?.error
                          ? qrMessage
                          : t(modalSpec.qrTitleKey ?? "account.qrTitle")}
                    </p>

                    {counting && secondsLeft !== null ? (
                      <StatusBadge size="sm" tone={secondsLeft <= 30 ? "warn" : "neutral"} className="font-mono tabular-nums">
                        {t("account.qrExpiresIn", { time: formatCountdown(secondsLeft) })}
                      </StatusBadge>
                    ) : null}

                    <p className="mx-auto max-w-[310px] text-caption leading-relaxed text-faint">
                      {t(modalSpec.qrHintKey ?? "account.qrHint")}
                    </p>
                  </div>

                  {qrStartError ||
                  proxyWaiting ||
                  qrState === "expired" ||
                  qrState === "error" ||
                  qr?.error ||
                  (!qr && !qrLoading) ? (
                    <Button
                      size="sm"
                      variant="secondary"
                      disabled={qrLoading}
                      onClick={() => void startQr(modalPlatform)}
                    >
                      <RefreshCw className="h-3.5 w-3.5" />
                      <span>{t("account.qrRefresh")}</span>
                    </Button>
                  ) : null}
                </div>
              ) : (
                /* 手动粘贴 Cookie 面板 */
                <div className="space-y-3">
                  <textarea
                    value={draft}
                    onChange={(event) => setDraft(event.target.value)}
                    placeholder={t("account.cookiePlaceholder")}
                    spellCheck={false}
                    rows={4}
                    className="focus-ring w-full resize-none rounded-ctl border border-line bg-canvas px-3 py-2.5 font-mono text-caption leading-relaxed text-ink transition-colors placeholder:text-faint"
                  />
                  <div className="flex items-center justify-between gap-3">
                    <span className="inline-flex min-w-0 items-center gap-1.5 text-caption text-faint">
                      <Lock className="h-3 w-3 shrink-0" />
                      <span className="truncate">{t("account.cookieHint")}</span>
                    </span>
                    <div className="flex shrink-0 items-center gap-1.5">
                      <Button size="sm" variant="secondary" onClick={closeAuthModal}>
                        {t("account.cancel")}
                      </Button>
                      <Button
                        size="sm"
                        variant="primary"
                        disabled={savingCookie || draft.trim().length === 0}
                        onClick={() => void saveCookie(modalPlatform)}
                      >
                        {savingCookie ? t("account.saving") : t("account.saveVerify")}
                      </Button>
                    </div>
                  </div>
                </div>
              )}
            </div>
          </DialogContent>
        ) : null}
      </Dialog>
    </div>
  );
}
