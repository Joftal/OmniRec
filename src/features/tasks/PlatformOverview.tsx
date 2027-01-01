import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { ChevronDown, ChevronRight, ChevronUp } from "lucide-react";
import { Button, cx } from "../../components/ui/Controls";
import InfoTip from "../../components/ui/InfoTip";
import { isTauri, onWindowVisibility } from "../../lib/ipc";
import type { RoomView } from "../../lib/bindings/RoomView";
import type { TaskCenter } from "../../lib/bindings/TaskCenter";
import PlatformOverviewDrawer from "./PlatformOverviewDrawer.tsx";
import { PlatformMark, TrendSparkline } from "./PlatformOverviewParts.tsx";
import {
  hasBlockingTopLayer,
  isUsableFocusTarget,
  shouldRestoreFocusAfterClose,
} from "./taskFocus.ts";
import {
  LOGIN_TEXT,
  MONITOR_TEXT,
  TONE_TEXT,
  buildOverviewModel,
  countText,
  formatClock,
  formatDateTime,
  formatDuration,
  formatLatency,
  formatPercent,
  legacyUnknownReason,
  monitorDisplayText as monitorTextFor,
  nonNegativeCount,
  overviewAuthRatio,
  overviewHeadlineItems,
  overviewHeadlineSummary,
  platformDisplayName,
  recordingParts,
  recordingShortText,
  relatedRunsFor,
  roomReasonEntries,
  roomReasonLabel,
  roomReasonSummaryText,
  taskPlatformsKey,
  type OverviewHeadlineItem,
  type RealRowModel,
  type RelatedRuns,
} from "./platformOverviewModel.ts";
import {
  buildTrendView,
  sessionTrendStore,
  type TrendSample,
  type TrendView,
} from "./platformOverviewSampler.ts";
import "./PlatformOverview.css";

export type PlatformOverviewProps = {
  center: TaskCenter;
  views: Record<string, RoomView>;
  platformFilter: string | null;
  onFilter: (platform: string | null) => void;
  onOpenRun: (id: string) => void;
  onOpenAccount: (platform: string) => void;
  onOpenRoom: (id: string) => void;
  onShowRecordings: (platform: string) => void;
  onDetailOpen?: () => void;
  viewsUnavailable: boolean;
  stale: boolean;
};

const EMPTY_TREND: TrendView = buildTrendView([]);
/** 折叠偏好只在前端会话内跨页面保留，不写入 WebKit 持久存储，避免隔离实例串用。 */
let overviewCollapsedSession = false;
/** 13 列：平台、登录、监控、上次/下次、房间、在播、未播、待确认、暂停、录制、成功率、趋势、详情。 */
const COLUMN_WIDTHS = [
  "11%",
  "8%",
  "9%",
  "8.5%",
  "5%",
  "5%",
  "5.5%",
  "8%",
  "5.5%",
  "11%",
  "8.5%",
  "7.5%",
  "7.5%",
];

/** 摘要中 count=1 时改用自然单数文案（英文 1 room / 1 recording，避免 room(s)）。 */
const HEADLINE_SINGULAR_KEYS: Record<string, string> = {
  "taskPlatforms.headlineMonitorFailedCount": "taskPlatforms.headlineMonitorFailedCountOne",
  "taskPlatforms.headlineMonitorThrottledCount": "taskPlatforms.headlineMonitorThrottledCountOne",
  "taskPlatforms.headlineMonitorRetryCount": "taskPlatforms.headlineMonitorRetryCountOne",
  "taskPlatforms.headlineMonitorStaleCount": "taskPlatforms.headlineMonitorStaleCountOne",
  "taskPlatforms.headlineMonitorUnknownCount": "taskPlatforms.headlineMonitorUnknownCountOne",
  "taskPlatforms.headlineRecRoomOffline": "taskPlatforms.headlineRecRoomOfflineOne",
  "taskPlatforms.headlineRecRoomPaused": "taskPlatforms.headlineRecRoomPausedOne",
  "taskPlatforms.headlineRecRoomUnconfirmed": "taskPlatforms.headlineRecRoomUnconfirmedOne",
};

function shortLabel(
  translate: (key: string, params?: Record<string, string | number>) => string,
  info: { key: string; count: number | null },
): string {
  return info.count != null ? translate(info.key, { count: info.count }) : translate(info.key);
}

/** 待确认下方只显示首个短原因与“+N 类”，完整原因与计数保留在 title/aria。 */
function shortReasonText(
  row: RealRowModel,
  translate: (key: string) => string,
): string {
  if (row.rooms.unknown <= 0) return "";
  if (!row.roomReasons.available) return translate(legacyUnknownReason(row));
  const entries = roomReasonEntries(row.roomReasons);
  if (entries.length === 0) return "";
  const first = entries[0];
  const label = roomReasonLabel(first.reason, translate);
  return entries.length > 1 ? `${label} +${entries.length - 1}` : label;
}

export default function PlatformOverview({
  center,
  views,
  platformFilter,
  onFilter,
  onOpenRun,
  onOpenAccount,
  onOpenRoom,
  onShowRecordings,
  onDetailOpen,
  viewsUnavailable,
  stale,
}: PlatformOverviewProps) {
  const { t } = useTranslation();
  const tr = (key: string, params?: Record<string, string | number>) =>
    params ? t(taskPlatformsKey(key), params) : t(taskPlatformsKey(key));
  const titleId = useId();
  const containerRef = useRef<HTMLElement | null>(null);
  const detailTriggerRef = useRef<HTMLElement | null>(null);
  const suppressDetailFocusRef = useRef(false);
  const previousDetailIdRef = useRef<string | null>(null);
  const sampledAtRef = useRef(0);
  const documentVisibleRef = useRef(
    typeof document === "undefined" ? true : !document.hidden,
  );
  const windowVisibleRef = useRef(true);
  const [viewToken] = useState<symbol>(() => Symbol("platform-overview"));

  const [collapsed, setCollapsed] = useState<boolean>(() => overviewCollapsedSession);
  const [detailId, setDetailId] = useState<string | null>(null);
  const [trends, setTrends] = useState<Record<string, TrendSample[]>>(() =>
    sessionTrendStore.getTrends(),
  );

  useEffect(() => {
    let disposed = false;
    let offWindowVisibility: (() => void) | undefined;
    sessionTrendStore.attach(viewToken);
    const syncDocument = () => {
      const visible = typeof document === "undefined" || !document.hidden;
      documentVisibleRef.current = visible;
      if (!visible) sessionTrendStore.noteSuspension();
    };
    syncDocument();
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", syncDocument);
    }
    if (isTauri()) {
      void onWindowVisibility((visible) => {
        if (disposed) return;
        windowVisibleRef.current = visible;
        if (!visible) sessionTrendStore.noteSuspension();
      })
        .then((stop) => {
          if (disposed) stop();
          else offWindowVisibility = stop;
        })
        .catch(() => undefined);
    }
    return () => {
      disposed = true;
      sessionTrendStore.detach(viewToken);
      if (typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", syncDocument);
      }
      offWindowVisibility?.();
    };
  }, [viewToken]);

  // 不新增轮询：父级每份可见且未过期的快照才采样，写入会话级有界缓存。
  // 组件卸载（离开任务页）后不再采样；窗口隐藏时也暂停，恢复可见后随新快照继续。
  useEffect(() => {
    if (stale) return;
    if (!documentVisibleRef.current || !windowVisibleRef.current) return;
    const atSec = center.generatedAt;
    if (!Number.isFinite(atSec) || atSec <= 0 || sampledAtRef.current === atSec) return;
    sampledAtRef.current = atSec;
    const atMs = atSec * 1000;
    const next = sessionTrendStore.record(atMs, center.platforms);
    setTrends((previous) => (previous === next ? previous : next));
  }, [center, stale]);

  const model = useMemo(
    () => buildOverviewModel(center, views, { stale, viewsUnavailable }),
    [center, views, stale, viewsUnavailable],
  );
  const summary = model.summary;

  const trendViews = useMemo(() => {
    const map: Record<string, TrendView> = {};
    for (const row of model.rows) {
      map[row.id] = buildTrendView(trends[row.id] ?? []);
    }
    return map;
  }, [model.rows, trends]);

  const detailTarget = useMemo(
    () => (detailId ? model.rows.find((row) => row.id === detailId) ?? null : null),
    [detailId, model.rows],
  );

  useEffect(() => {
    if (detailId && !detailTarget) setDetailId(null);
  }, [detailId, detailTarget]);

  useEffect(() => {
    if (detailId) {
      previousDetailIdRef.current = detailId;
      return;
    }
    const openedId = previousDetailIdRef.current;
    if (!openedId) return;
    previousDetailIdRef.current = null;
    if (suppressDetailFocusRef.current) {
      suppressDetailFocusRef.current = false;
      return;
    }
    const trigger = detailTriggerRef.current;
    detailTriggerRef.current = null;
    const frame = window.requestAnimationFrame(() => {
      if (hasBlockingTopLayer(document) || !shouldRestoreFocusAfterClose(document)) return;
      if (isUsableFocusTarget(trigger, document)) {
        trigger.focus({ preventScroll: true });
        return;
      }
      const row = Array.from(
        containerRef.current?.querySelectorAll<HTMLElement>("[data-platform-row]") ?? [],
      ).find(
        (element) =>
          element.dataset.platformRow === openedId && isUsableFocusTarget(element, document),
      );
      if (row) {
        row.focus({ preventScroll: true });
        return;
      }
      const fallback = Array.from(
        containerRef.current?.querySelectorAll<HTMLElement>("button") ?? [],
      ).find((element) => isUsableFocusTarget(element, document));
      fallback?.focus({ preventScroll: true });
    });
    return () => window.cancelAnimationFrame(frame);
  }, [detailId]);

  const openDetail = (id: string, trigger?: HTMLElement | null) => {
    onDetailOpen?.();
    detailTriggerRef.current =
      trigger ??
      (document.activeElement instanceof HTMLElement ? document.activeElement : null);
    suppressDetailFocusRef.current = false;
    setDetailId(id);
  };

  const closeDetail = useCallback((restoreFocus = true) => {
    if (!restoreFocus) suppressDetailFocusRef.current = true;
    setDetailId(null);
  }, []);

  const headlineItems = overviewHeadlineItems(model.rows, summary, {
    stale,
    viewsUnavailable,
  });
  const headlineText = (item: OverviewHeadlineItem, full = false) => {
    let key = full && item.fullKey ? item.fullKey : item.key;
    if (item.count === 1 && HEADLINE_SINGULAR_KEYS[key]) {
      key = HEADLINE_SINGULAR_KEYS[key];
    }
    const params: Record<string, string | number> = {};
    if (item.platform) {
      params.name = platformDisplayName(item.platform, (keyName) => t(keyName));
    }
    if (item.count != null) params.count = item.count;
    return Object.keys(params).length > 0 ? tr(key, params) : tr(key);
  };
  const headlineSummary = overviewHeadlineSummary(headlineItems);
  const orderedHeadlineItems = [...headlineSummary.visible, ...headlineSummary.hidden];
  const headlineFullText = orderedHeadlineItems
    .map((item) => headlineText(item, true))
    .join(" · ");
  const headlineNodes: ReactNode[] = [];
  headlineSummary.visible.forEach((item, index) => {
    if (index > 0) {
      headlineNodes.push(
        <span key={`hsep-${index}`} aria-hidden="true" className="text-faint">
          {" · "}
        </span>,
      );
    }
    headlineNodes.push(
      <span
        key={`${item.key}-${item.platform ?? ""}-${item.count ?? ""}-${index}`}
        className={TONE_TEXT[item.tone]}
      >
        {headlineText(item)}
      </span>,
    );
  });

  const footerRateText = formatPercent(summary.successRate);
  const footerRateTip =
    summary.totalChecks > 0
      ? tr("footerRateTip", {
          ok: summary.totalOk,
          count: summary.totalChecks,
        })
      : tr("footerRateTipEmpty");
  const footerAuthTitle = tr("footerAuthTitle", {
    ok: summary.authOk,
    expired: summary.authExpired,
    suspended: summary.authSuspended,
    none: summary.authNone,
    unknown: summary.authUnknown,
  });
  const footerLiveSummary = tr("footerLiveSummary", {
    live: summary.live,
    offline: summary.offline,
    unconfirmed: summary.unconfirmed,
    paused: summary.paused,
  });
  const footerRoomsEquation = tr("roomsBreakdownEquation", {
    rooms: summary.rooms,
    live: summary.live,
    offline: summary.offline,
    pending: summary.unconfirmed,
    paused: summary.paused,
  });
  const footerRecordingTip = tr("footerRecordingTip", {
    recording: summary.recording,
    issues: summary.recordingIssues,
  });
  const authRatio = overviewAuthRatio(summary);
  const footerAuthText = authRatio
    ? tr("footerAuth", { ok: authRatio.ok, total: authRatio.known })
    : "—";

  const renderRow = (row: RealRowModel) => {
    const health = row.health;
    const counts = row.rooms;
    const name = platformDisplayName(row.id, (key) => t(key));
    const selected = platformFilter === row.id;
    const loginInfo = LOGIN_TEXT[row.login];
    const monitorInfo = MONITOR_TEXT[row.monitor];
    const loginText = tr(loginInfo.key);
    const monitorShownText = monitorTextFor(row, (key) => tr(key));
    const recShort = recordingShortText(row.recording);
    const recShortText = shortLabel(tr, recShort);
    const recLongText =
      recordingParts(row.recording)
        .map((part) => tr(part.key, { count: part.count ?? 0 }))
        .join(" · ") || tr("recNone");
    const recTip = tr("recTip", { text: recLongText });
    const check = row.checks;
    const lastText =
      check.lastAt != null
        ? tr("lastCheck", { time: formatClock(check.lastAt) })
        : tr("lastCheckNone");
    const nextText =
      check.nextMode === "checking"
        ? tr("nextCheckChecking")
        : check.nextMode === "countdown" && check.nextSeconds != null
          ? tr("nextCheckIn", { seconds: check.nextSeconds })
          : tr("nextCheckNone");
    const liveSummary = tr("liveSummary", {
      live: counts.live,
      offline: counts.offline,
      unconfirmed: counts.unknown,
      paused: counts.paused,
    });
    const roomsEquation = tr("roomsBreakdownEquation", {
      rooms: counts.total,
      live: counts.live,
      offline: counts.offline,
      pending: counts.unknown,
      paused: counts.paused,
    });
    const reasonFullText =
      counts.unknown > 0
        ? row.roomReasons.available
          ? roomReasonSummaryText(row.roomReasons, (key) => tr(key))
          : tr(legacyUnknownReason(row))
        : "";
    const reasonShortText = shortReasonText(row, (key) => tr(key));
    const unknownTitle = [
      liveSummary,
      tr("scopeUnknown"),
      reasonFullText
        ? row.roomReasons.available
          ? tr("reasonLabelInline", { reason: reasonFullText })
          : tr("legacyReasonHint", { reason: reasonFullText })
        : "",
    ]
      .filter(Boolean)
      .join(" · ");
    const reasonWarn =
      row.roomReasons.available &&
      (row.roomReasons.counts.failed > 0 ||
        row.roomReasons.counts.network > 0 ||
        row.roomReasons.counts.throttled > 0 ||
        row.roomReasons.counts.retry > 0 ||
        row.roomReasons.counts.stale > 0);
    const rateTip =
      row.quality.count > 0
        ? tr("rateTip", {
            count: row.quality.count,
            ok: row.quality.ok,
            alerts: row.quality.alerts,
            throttled: row.quality.throttled,
            failed: row.quality.failed,
            retry: row.quality.retry,
            unknown: row.quality.unknown,
            latency:
              row.quality.latencyMs != null
                ? tr("latencyPart", { latency: formatLatency(row.quality.latencyMs) })
                : tr("latencyNonePart"),
            since:
              row.quality.since != null
                ? formatDateTime(row.quality.since)
                : tr("sinceUnknown"),
          })
        : tr("rateTipNoSamples");
    const trendView = trendViews[row.id] ?? EMPTY_TREND;
    const trendRangeStart = formatClock(trendView.rangeStart / 1000);
    const trendRangeEnd = formatClock(trendView.rangeEnd / 1000);
    const trendSpan = formatDuration(trendView.spanMs);
    const trendTipBase =
      trendView.latest != null
        ? tr("trendTip", {
            current: trendView.latest,
            peak: trendView.peak ?? 0,
            samples: trendView.sampleCount,
            start: trendRangeStart,
            end: trendRangeEnd,
            span: trendSpan,
          })
        : tr("trendTipEmpty");
    const trendTip = stale ? `${trendTipBase}${tr("trendStaleSuffix")}` : trendTipBase;
    const rowAria = tr("rowAria", {
      name,
      login: loginText,
      monitor: monitorShownText,
      status: `${liveSummary} · ${recShortText}`,
    });
    const monitorTitle = [monitorShownText, tr("scopeMonitor")].join(" · ");
    const recordingCount = nonNegativeCount(health.recording);
    const recToneClass =
      row.recording.tone === "warn"
        ? "text-warn"
        : row.recording.tone === "ok"
          ? "text-live"
          : "text-faint";

    return (
      <tr
        key={row.id}
        data-platform-row={row.id}
        tabIndex={0}
        aria-label={rowAria}
        onClick={(event) => openDetail(row.id, event.currentTarget)}
        onKeyDown={(event) => {
          if (event.target !== event.currentTarget) return;
          if (event.key === "Enter" || event.key === " ") {
            event.preventDefault();
            openDetail(row.id, event.currentTarget);
          }
        }}
        className={cx("po-row", selected && "is-active")}
      >
        <td>
          <button
            type="button"
            aria-pressed={selected}
            title={
              selected
                ? tr("clearPlatformFilter", { name })
                : tr("filterPlatform", { name })
            }
            onClick={(event) => {
              event.stopPropagation();
              onFilter(selected ? null : row.id);
            }}
            className={cx(
              "inline-flex max-w-full min-w-0 items-center gap-1.5 rounded-ctl px-1 py-0.5 text-left text-strong font-semibold tracking-[-0.006em] transition-colors hover:bg-accent-soft hover:text-accent-text focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-accent",
              selected ? "text-accent-text" : "text-ink",
            )}
          >
            <PlatformMark platform={row.id} size="sm" />
            <span className="truncate">{name}</span>
          </button>
        </td>
        <td>
          <span
            className={cx(
              "inline-flex max-w-full items-center truncate whitespace-nowrap text-caption font-medium",
              TONE_TEXT[loginInfo.tone],
            )}
            title={loginText}
          >
            {loginText}
          </span>
        </td>
        <td>
          <span
            className={cx(
              "inline-flex max-w-full items-center truncate whitespace-nowrap text-caption font-medium",
              TONE_TEXT[monitorInfo.tone],
            )}
            title={monitorTitle}
          >
            {monitorShownText}
          </span>
        </td>
        <td>
          <div className="flex min-w-0 flex-col gap-px tabular-nums">
            <span className="truncate text-caption leading-4 text-ink-soft" title={lastText}>
              {lastText}
            </span>
            <span className="truncate text-meta leading-4 text-faint" title={nextText}>
              {nextText}
            </span>
          </div>
        </td>
        <td className="po-center">
          <span
            className="tnum text-caption font-medium text-ink"
            title={`${roomsEquation} · ${tr("scopeRooms")}`}
          >
            {countText(counts.total)}
          </span>
        </td>
        <td className="po-center">
          <span
            className="tnum text-caption font-medium text-ink"
            title={`${liveSummary} · ${tr("scopeLive")}`}
          >
            {countText(counts.live)}
          </span>
        </td>
        <td className="po-center">
          <span
            className={cx(
              "tnum text-caption font-medium",
              counts.offline > 0 ? "text-ink" : "text-faint",
            )}
            title={tr("scopeOffline")}
          >
            {countText(counts.offline)}
          </span>
        </td>
        <td className="po-center">
          <div
            role="group"
            aria-label={unknownTitle}
            title={unknownTitle}
            className="flex min-w-0 flex-col items-center justify-center gap-0.5 leading-none"
          >
            <span
              className={cx(
                "tnum text-caption font-medium",
                counts.unknown > 0 ? "text-ink" : "text-faint",
              )}
            >
              {countText(counts.unknown)}
            </span>
            {reasonShortText ? (
              <span
                className={cx(
                  "max-w-full truncate text-micro leading-3",
                  reasonWarn ? "text-warn" : "text-muted",
                )}
              >
                {reasonShortText}
              </span>
            ) : null}
          </div>
        </td>
        <td className="po-center">
          <span
            className={cx(
              "tnum text-caption font-medium",
              counts.paused > 0 ? "text-ink" : "text-faint",
            )}
            title={tr("scopePaused")}
          >
            {countText(counts.paused)}
          </span>
        </td>
        <td className="po-center">
          <div className="flex min-w-0 flex-col items-center justify-center gap-0.5 leading-none">
            {recordingCount > 0 ? (
              <button
                type="button"
                title={tr("recordingsOpen", { name })}
                aria-label={tr("recordingsOpen", { name })}
                onClick={(event) => {
                  event.stopPropagation();
                  onShowRecordings(row.id);
                }}
                className="tnum inline-flex h-6 min-w-7 items-center justify-center rounded-ctl px-1.5 text-caption font-semibold text-ink transition-colors hover:bg-accent-soft hover:text-accent-text focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-accent"
              >
                {countText(health.recording)}
              </button>
            ) : (
              <span
                title={recTip}
                className="tnum inline-flex h-6 min-w-7 items-center justify-center px-1.5 text-caption font-semibold text-ink"
              >
                {countText(health.recording)}
              </span>
            )}
            {row.recording.total > 0 ? (
              <span
                title={recTip}
                className={cx(
                  "inline-block max-w-full truncate text-micro font-medium leading-3",
                  recToneClass,
                )}
              >
                {recShortText}
              </span>
            ) : null}
          </div>
        </td>
        <td className="po-right">
          <div
            title={rateTip}
            aria-label={rateTip}
            role="note"
            className="flex w-full min-w-0 flex-col items-end text-right"
          >
            <span
              className={cx(
                "tnum whitespace-nowrap text-caption font-semibold leading-4",
                row.quality.rate != null ? "text-ink" : "text-faint",
              )}
            >
              {formatPercent(row.quality.rate)}
            </span>
            <span className="whitespace-nowrap text-micro leading-3 tabular-nums text-faint">
              {formatLatency(row.quality.latencyMs)}
            </span>
          </div>
        </td>
        <td className="po-right">
          <TrendSparkline view={trendView} label={trendTip} />
        </td>
        <td>
          <button
            type="button"
            onClick={(event) => {
              event.stopPropagation();
              openDetail(row.id, event.currentTarget);
            }}
            aria-label={tr("entryDetailsAria", { name })}
            className="-ml-1 inline-flex items-center gap-0.5 whitespace-nowrap rounded-ctl px-1 py-0.5 text-meta font-medium text-muted transition-colors hover:bg-accent-soft hover:text-accent-text focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-accent"
          >
            {tr("entryDetails")}
            <ChevronRight size={10} aria-hidden="true" />
          </button>
        </td>
      </tr>
    );
  };

  const relatedForDetail = detailTarget
    ? relatedRunsFor(center, detailTarget.id)
    : ({ items: [], active: 0, queued: 0, history: 0 } as RelatedRuns);

  return (
    <section
      ref={containerRef}
      aria-labelledby={titleId}
      className="flex-none overflow-hidden rounded-panel border border-line bg-surface shadow-card"
    >
      <div
        className={cx(
          "pov-head flex items-center justify-between gap-2.5 pl-[18px] pr-3",
          !collapsed && "border-b border-line",
        )}
      >
        <div className="flex min-w-0 flex-1 items-baseline gap-2">
          <h2
            id={titleId}
            className="shrink-0 whitespace-nowrap text-strong font-semibold tracking-[-0.008em] text-ink"
          >
            {tr("title")}
          </h2>
          <span
            className="flex min-w-0 flex-1 items-baseline gap-1.5"
            title={headlineFullText}
          >
            <span
              className="min-w-0 flex-1 truncate text-caption leading-4 text-muted"
              aria-hidden="true"
            >
              {headlineNodes}
            </span>
            {headlineSummary.overflowCount > 0 ? (
              <span
                className="shrink-0 whitespace-nowrap text-caption leading-4 text-muted"
                aria-hidden="true"
              >
                {tr("headlineMore", { count: headlineSummary.overflowCount })}
              </span>
            ) : null}
            <span className="sr-only">{headlineFullText}</span>
          </span>
        </div>
        <div className="flex shrink-0 items-center gap-1.5">
          <Button
            size="sm"
            variant="ghost"
            aria-label={collapsed ? tr("expand") : tr("collapse")}
            title={collapsed ? tr("expandHint") : tr("collapseHint")}
            onClick={() => {
              const next = !collapsed;
              overviewCollapsedSession = next;
              setCollapsed(next);
            }}
          >
            {collapsed ? tr("expand") : tr("collapse")}
            {collapsed ? (
              <ChevronDown size={13} aria-hidden="true" />
            ) : (
              <ChevronUp size={13} aria-hidden="true" />
            )}
          </Button>
        </div>
      </div>
      {!collapsed ? (
        <div>
          <div className="po-scroll">
            <table className="po-table" aria-label={tr("tableLabel")}>
              <colgroup>
                {COLUMN_WIDTHS.map((width, index) => (
                  <col key={index} style={{ width }} />
                ))}
              </colgroup>
              <thead>
                <tr>
                  <th scope="col">{tr("colPlatform")}</th>
                  <th scope="col">{tr("colLogin")}</th>
                  <th scope="col">
                    <span className="inline-flex items-center gap-1">
                      <span className="truncate">{tr("colMonitor")}</span>
                      <InfoTip content={tr("scopeMonitor")} label={tr("scopeLabel")} />
                    </span>
                  </th>
                  <th scope="col">{tr("colChecks")}</th>
                  <th scope="col" className="po-center" title={tr("scopeRoomBuckets")}>
                    {tr("colRooms")}
                  </th>
                  <th scope="col" className="po-center">
                    {tr("colLive")}
                  </th>
                  <th scope="col" className="po-center">
                    {tr("colOffline")}
                  </th>
                  <th scope="col" className="po-center">
                    {tr("colLiveUnknown")}
                  </th>
                  <th scope="col" className="po-center">
                    {tr("colPaused")}
                  </th>
                  <th scope="col" className="po-center">
                    <span className="inline-flex items-center justify-center gap-1">
                      <span className="truncate">{tr("colRecording")}</span>
                      <InfoTip
                        content={tr("scopeRecording")}
                        label={tr("scopeLabel")}
                      />
                    </span>
                  </th>
                  <th scope="col" className="po-right">
                    <span className="inline-flex items-center justify-end gap-1">
                      <span className="truncate">{tr("colSuccess")}</span>
                      <InfoTip
                        content={`${tr("scopeRate")} ${tr("scopeLatency")}`}
                        label={tr("scopeLabel")}
                      />
                    </span>
                  </th>
                  <th scope="col" className="po-right">
                    <span className="inline-flex items-center justify-end gap-1">
                      <span className="truncate">{tr("colTrend")}</span>
                      <InfoTip content={tr("scopeTrend")} label={tr("scopeLabel")} />
                    </span>
                  </th>
                  <th scope="col">{tr("colEntry")}</th>
                </tr>
              </thead>
              <tbody>
                {model.rows.length === 0 ? (
                  <tr>
                    <td colSpan={13} className="po-empty-cell">
                      <strong className="mb-0.5 block text-body font-semibold text-ink">
                        {tr("emptyTitle")}
                      </strong>
                      <span>{tr("emptyNone")}</span>
                    </td>
                  </tr>
                ) : (
                  model.rows.map(renderRow)
                )}
              </tbody>
              <tfoot>
                <tr>
                  <td>
                    <span
                      className="block truncate font-semibold text-ink-soft"
                      title={tr("footerLabel", { count: summary.platformCount })}
                    >
                      {tr("footerLabel", { count: summary.platformCount })}
                    </span>
                  </td>
                  <td>
                    <span
                      className={cx(
                        "text-caption",
                        summary.authExpired > 0 || summary.authSuspended > 0 ? "text-warn" : "text-muted",
                      )}
                      title={footerAuthTitle}
                    >
                      {footerAuthText}
                    </span>
                  </td>
                  <td>
                    <span className="text-caption text-faint">—</span>
                  </td>
                  <td>
                    <span className="text-caption text-faint">—</span>
                  </td>
                  <td className="po-center">
                    <span
                      className="tnum text-caption font-semibold text-ink"
                      title={footerRoomsEquation}
                    >
                      {summary.rooms}
                    </span>
                  </td>
                  <td className="po-center">
                    <span
                      className="tnum text-caption font-semibold text-ink"
                      title={footerLiveSummary}
                    >
                      {summary.live}
                    </span>
                  </td>
                  <td className="po-center">
                    <span
                      className="tnum text-caption font-semibold text-ink"
                      title={footerLiveSummary}
                    >
                      {summary.offline}
                    </span>
                  </td>
                  <td className="po-center">
                    <span
                      className="tnum text-caption font-semibold text-ink"
                      title={footerLiveSummary}
                    >
                      {summary.unconfirmed}
                    </span>
                  </td>
                  <td className="po-center">
                    <span
                      className="tnum text-caption font-semibold text-ink"
                      title={footerLiveSummary}
                    >
                      {summary.paused}
                    </span>
                  </td>
                  <td className="po-center">
                    <span
                      className="tnum text-caption font-semibold text-ink"
                      title={footerRecordingTip}
                    >
                      {summary.recording}
                    </span>
                  </td>
                  <td className="po-right">
                    <span
                      title={footerRateTip}
                      className={cx(
                        "tnum text-caption",
                        summary.successRate != null ? "text-muted" : "text-faint",
                      )}
                    >
                      {footerRateText}
                    </span>
                  </td>
                  <td className="po-right">
                    <span className="text-caption text-faint">—</span>
                  </td>
                  <td>
                    <span className="text-caption text-faint">—</span>
                  </td>
                </tr>
              </tfoot>
            </table>
          </div>
        </div>
      ) : null}
      {detailTarget ? (
        <PlatformOverviewDrawer
          row={detailTarget}
          views={views}
          viewsUnavailable={viewsUnavailable}
          stale={stale}
          trend={trendViews[detailTarget.id] ?? EMPTY_TREND}
          related={relatedForDetail}
          filterActive={platformFilter === detailTarget.id}
          onClose={closeDetail}
          onFilter={onFilter}
          onOpenRun={onOpenRun}
          onOpenAccount={onOpenAccount}
          onOpenRoom={onOpenRoom}
        />
      ) : null}
    </section>
  );
}
