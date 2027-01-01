import { useEffect, useId, useMemo, useRef, useState } from "react";
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { ChevronRight, X } from "lucide-react";
import { createPortal } from "react-dom";
import { Button, cx } from "../../components/ui/Controls";
import InfoTip from "../../components/ui/InfoTip";
import InlineAlert from "../../components/ui/InlineAlert";
import { sanitizeDisplayText } from "../../lib/describeError";
import { activateFocusTrap } from "../../lib/focusTrap";
import { layerHandlesKey } from "../../lib/keyboard";
import { SoopAccess, soopAccessText, soopPeriodText } from "../../components/SoopAccess";
import type { RoomView } from "../../lib/bindings/RoomView";
import { recordingForRun, runStatus } from "./runStatus.ts";
import { platformSupportsQr } from "./taskListLogic.ts";
import {
  LOGIN_TEXT,
  MONITOR_TEXT,
  RELATED_LIST_PAGE,
  ROOM_LIST_PAGE,
  ROOM_PENDING_REASONS,
  ROOM_REASON_KEYS,
  ROOM_ROUTES,
  ROOM_ROUTE_KEYS,
  TONE_TEXT,
  checkDisplay,
  countText,
  formatBytes,
  formatClock,
  formatDateTime,
  formatDuration,
  formatLatency,
  formatPercent,
  isOutcomeProblemMonitor,
  legacyUnknownReason,
  monitorDisplayText,
  monitorHasActiveChecks,
  monitorOutcomeText,
  nextVisibleCount,
  nonNegativeCount,
  pendingReasonDigest,
  platformDisplayName,
  platformIssueInfo,
  recordingParts,
  recordingShortText,
  roomReasonSummaryText,
  roomStateItemText,
  roomStateItems,
  routeLabel,
  routeMix,
  taskPlatformsKey,
  type RealRowModel,
  type RelatedRuns,
} from "./platformOverviewModel.ts";
import { trendShape, type TrendView } from "./platformOverviewSampler.ts";
import { PlatformMark } from "./PlatformOverviewParts.tsx";

type NoticeTone = "info" | "warning" | "error";
type Notice = { tone: NoticeTone; title: string; body: string };

const NOTICE_RANK: Record<NoticeTone, number> = { error: 0, warning: 1, info: 2 };

type Props = {
  row: RealRowModel;
  views: Record<string, RoomView>;
  viewsUnavailable: boolean;
  stale: boolean;
  trend: TrendView;
  related: RelatedRuns;
  filterActive: boolean;
  onClose: (restoreFocus?: boolean) => void;
  onFilter: (platform: string | null) => void;
  onOpenRun: (id: string) => void;
  onOpenAccount: (platform: string) => void;
  onOpenRoom: (id: string) => void;
};

const RUN_TONE_TEXT: Record<string, string> = {
  live: "text-live",
  recording: "text-rec",
  warning: "text-warn",
  processing: "text-accent-text",
  neutral: "text-muted",
};

export default function PlatformOverviewDrawer({
  row,
  views,
  viewsUnavailable,
  stale,
  trend,
  related,
  filterActive,
  onClose,
  onFilter,
  onOpenRun,
  onOpenAccount,
  onOpenRoom,
}: Props) {
  const { t } = useTranslation();
  const titleId = useId();
  const panelRef = useRef<HTMLElement | null>(null);
  const tr = (key: string, params?: Record<string, string | number>) =>
    params ? t(taskPlatformsKey(key), params) : t(taskPlatformsKey(key));

  const [roomLimit, setRoomLimit] = useState(ROOM_LIST_PAGE);
  const [relatedLimit, setRelatedLimit] = useState(RELATED_LIST_PAGE);

  useEffect(() => {
    setRoomLimit(ROOM_LIST_PAGE);
    setRelatedLimit(RELATED_LIST_PAGE);
  }, [row.id]);

  useEffect(() => {
    const panel = panelRef.current;
    if (!panel) return;
    const release = activateFocusTrap(panel);
    panel.focus({ preventScroll: true });
    return () => release();
  }, []);

  useEffect(() => {
    const handler = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      if (layerHandlesKey(event, panelRef.current)) return;
      event.preventDefault();
      event.stopPropagation();
      onClose(true);
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [onClose]);

  const health = row.health;
  const counts = row.rooms;
  const name = platformDisplayName(row.id, (key) => t(key));
  const loginInfo = LOGIN_TEXT[row.login];
  const monitorInfo = MONITOR_TEXT[row.monitor];
  const monitorText = monitorDisplayText(row, (key) => tr(key));
  const roomList = useMemo(
    () => roomStateItems(row, views, { viewsUnavailable }),
    [row, views, viewsUnavailable],
  );
  const visibleRooms = roomList.items.slice(0, roomLimit);
  const relatedItems = related.items.slice(0, relatedLimit);
  const routes = useMemo(
    () => routeMix(row.roomStates, counts.total),
    [row.roomStates, counts.total],
  );

  const outcomeInfo = monitorOutcomeText(row.outcome);
  const outcomeDisplay = { text: tr(outcomeInfo.key), tone: outcomeInfo.tone };
  const outcomeText = row.outcomePartial
    ? tr("outcomePartial", { outcome: outcomeDisplay.text })
    : outcomeDisplay.text;

  const recShort = recordingShortText(row.recording);
  const recShortLabel =
    recShort.count != null ? tr(recShort.key, { count: recShort.count }) : tr(recShort.key);
  const recParts = recordingParts(row.recording);
  const recFullLabel =
    recParts.length > 0
      ? recParts.map((part) => tr(part.key, { count: part.count ?? 0 })).join(" · ")
      : tr("recNone");
  // 单项或零录制时不再在标题行与正文重复同一句“暂无录制”/同一状态。
  const recBreakdown = recParts.length > 1 ? recFullLabel : null;
  // 多异常录制合并为一条提示：只列异常/待确认部分，保留真实房态原因，不重复正常范围。
  const recIssueParts = recParts.filter((part) => part.key !== "taskPlatforms.recNormal");
  const recIssueBaseText =
    recIssueParts.length > 0
      ? recIssueParts.map((part) => tr(part.key, { count: part.count ?? 0 })).join(" · ")
      : recShortLabel;
  const recReasonSet = new Set<string>();
  for (const state of row.roomStates ?? []) {
    if (!state.recording || state.liveState !== "unknown" || state.reason === "paused") continue;
    recReasonSet.add(state.reason ?? "unknown");
  }
  // 仅在确有房态待确认的录制时列明原因标签，避免与未匹配快照的数字混算。
  const recReasonText =
    row.recording.roomUnconfirmed > 0
      ? ROOM_PENDING_REASONS.filter((reason) => recReasonSet.has(reason))
          .map((reason) => tr(ROOM_REASON_KEYS[reason]))
          .join(" · ")
      : "";
  const checks = checkDisplay(health, row.monitor, stale);
  const roomsEquation = tr("roomsBreakdownEquation", {
    rooms: counts.total,
    live: counts.live,
    offline: counts.offline,
    pending: counts.unknown,
    paused: counts.paused,
  });
  const pendingDigest = pendingReasonDigest(row.roomReasons, counts.unknown);
  const singlePendingReason = counts.unknown > 0 ? pendingDigest.singleReason : null;
  const pendingReasonText =
    counts.unknown <= 0
      ? ""
      : row.roomReasons.available
        ? roomReasonSummaryText(row.roomReasons, (key) => tr(key))
        : tr("legacyReasonHint", { reason: tr(legacyUnknownReason(row)) });
  // 全部待确认房间只有同一原因且该原因已在上方待确认原因卡展示时，录制提示不再重复同一句原因。
  const recReasonDuplicate =
    singlePendingReason != null &&
    recReasonSet.size === 1 &&
    recReasonSet.has(singlePendingReason);
  const recNoticeText =
    recReasonText && !recReasonDuplicate
      ? `${recIssueBaseText} · ${tr("noticeRecRoomReasons", { reasons: recReasonText })}`
      : recIssueBaseText;

  const notices: Notice[] = [];
  if (stale) {
    notices.push({
      tone: "warning",
      title: tr("noticeStaleTitle"),
      body: tr("noticeStaleBody"),
    });
  }
  if (viewsUnavailable) {
    notices.push({
      tone: "warning",
      title: tr("noticeViewsUnavailableTitle"),
      body: tr("noticeViewsUnavailableBody"),
    });
  }
  if (row.login === "expired") {
    const knownPlatform =
      row.id === "bilibili" || row.id === "douyu" || row.id === "huya" || row.id === "douyin";
    const expiredBodyKey = row.id === "soop" ? "noticeExpiredBodySoop" : knownPlatform
      ? platformSupportsQr(row.id)
        ? "noticeExpiredBodyQr"
        : "noticeExpiredBodyCookie"
      : "noticeExpiredBody";
    notices.push({
      tone: "error",
      title: tr("noticeExpiredTitle"),
      body: tr(expiredBodyKey, {
        monitor: monitorText,
      }),
    });
  } else if (row.login === "suspended") {
    notices.push({
      tone: "warning",
      title: tr(loginInfo.key),
      body: t("account.suspendedHint"),
    });
  } else if (row.login === "unknown") {
    notices.push({
      tone: "warning",
      title: tr("noticeAuthUnknownTitle"),
      body: tr("noticeAuthUnknownBody"),
    });
  }
  if (!stale) {
    if (isOutcomeProblemMonitor(row.monitor)) {
      notices.push({
        tone: "warning",
        title: tr("noticeOutcomeTitle"),
        body: tr(row.outcomePartial ? "noticeOutcomePartialBody" : "noticeOutcomeBody", {
          outcome: outcomeText,
        }),
      });
    } else if (row.monitor === "disabled") {
      notices.push({
        tone: "warning",
        title: tr("noticeMonitorOffTitle"),
        body: tr("noticeMonitorOffBody"),
      });
    } else if (row.monitor === "no-rooms") {
      notices.push({
        tone: "info",
        title: tr("noticeNoRoomsTitle"),
        body: tr("noticeNoRoomsBody"),
      });
    } else if (row.monitor === "all-paused") {
      notices.push({
        tone: "warning",
        title: tr("noticeAllPausedTitle"),
        body: tr("noticeAllPausedBody", { count: counts.paused }),
      });
    } else if (row.monitor === "backoff") {
      notices.push({
        tone: "warning",
        title: tr("noticeBackoffTitle"),
        body: tr("noticeBackoffBody"),
      });
    } else if (row.monitor === "checking") {
      notices.push({
        tone: "info",
        title: tr("noticeCheckingTitle"),
        body: tr("noticeCheckingBody"),
      });
    } else if (row.monitor === "unknown") {
      notices.push({
        tone: "warning",
        title: tr("noticeUnknownTitle"),
        body: tr("noticeUnknownBody"),
      });
    } else if (row.monitor === "not-checked") {
      notices.push({
        tone: "warning",
        title: tr("noticeNotCheckedTitle"),
        body: tr("noticeNotCheckedBody"),
      });
    } else if (row.monitor === "first-pending") {
      notices.push({
        tone: "info",
        title: tr("noticeFirstCheckTitle"),
        body: tr("noticeFirstCheckBody"),
      });
    }
  }
  if (row.recording.issueCount > 0) {
    if (row.recording.unavailable) {
      notices.push({
        tone: "warning",
        title: tr("noticeRecUnavailableTitle"),
        body: tr("noticeRecUnavailableBody", { count: row.recording.total }),
      });
    } else {
      notices.push({
        tone: "warning",
        title: tr("noticeRecIssueTitle"),
        body: tr("noticeRecIssueBody", { text: recNoticeText }),
      });
    }
  }
  // 异常优先：错误 → 警告 → 提示；正常状态不再显示大段绿色通知。
  notices.sort((a, b) => NOTICE_RANK[a.tone] - NOTICE_RANK[b.tone]);

  const W = 400;
  const H = 64;
  const top = 6;
  const bottom = 56;
  const shape = trendShape(trend);
  const trendAllZero = (trend.peak ?? 0) <= 0;
  const yMax = Math.max(1, trend.peak ?? 0);
  const trendSpanMs = Math.max(0, trend.rangeEnd - trend.rangeStart);
  const xOf = (at: number) => {
    if (trendSpanMs <= 0) return W / 2;
    const ratio = (at - trend.rangeStart) / trendSpanMs;
    return Math.max(0, Math.min(W, ratio * W));
  };
  const yOf = (value: number) => {
    const ratio = Math.max(0, Math.min(1, value / yMax));
    return bottom - ratio * (bottom - top);
  };
  const chartSegments = trend.segments.map((segment) => {
    const points = segment.map((point) => ({
      x: xOf(point.at),
      y: yOf(point.value),
      at: point.at,
      value: point.value,
    }));
    const line = points
      .map((point, index) => `${index === 0 ? "M" : "L"}${point.x.toFixed(2)} ${point.y.toFixed(2)}`)
      .join(" ");
    const area =
      points.length > 1
        ? `${line} L${points[points.length - 1].x.toFixed(2)} ${bottom} L${points[0].x.toFixed(2)} ${bottom} Z`
        : null;
    return { points, line, area };
  });
  const latestChartPoints = chartSegments[chartSegments.length - 1]?.points;
  const latestChartPoint =
    latestChartPoints && latestChartPoints.length > 0
      ? latestChartPoints[latestChartPoints.length - 1]
      : null;
  const showLatestChartDot = Boolean(latestChartPoints && latestChartPoints.length > 1);
  const trendStartText = formatClock(trend.rangeStart / 1000);
  const trendEndText = formatClock(trend.rangeEnd / 1000);
  const trendSpanText = formatDuration(trend.spanMs);
  const trendRangeText =
    trend.latest == null
      ? ""
      : trend.sampleCount <= 1
        ? tr("trendRangeSingle", { start: trendStartText })
        : tr("trendRange", {
            start: trendStartText,
            end: trendEndText,
            span: trendSpanText,
            samples: trend.sampleCount,
          });
  const trendLabel =
    trend.latest != null
      ? tr("trendAria", {
          current: trend.latest,
          peak: trend.peak ?? 0,
          samples: trend.sampleCount,
          start: trendStartText,
          end: trendEndText,
          span: trendSpanText,
        })
      : tr("trendEmpty");

  const issueInfo = platformIssueInfo(row.login, row.monitor, row.recording);
  const safeHealthMessage = row.health.message ? sanitizeDisplayText(row.health.message) : null;
  const baseIssueText =
    safeHealthMessage ??
    (issueInfo.count != null
      ? tr(issueInfo.key, { count: issueInfo.count })
      : tr(issueInfo.key));
  const issueText =
    !safeHealthMessage &&
    row.outcomePartial &&
    row.login !== "expired" &&
    row.login !== "suspended" &&
    row.login !== "unknown" &&
    isOutcomeProblemMonitor(row.monitor)
      ? tr("outcomePartial", { outcome: baseIssueText })
      : baseIssueText;
  const issueTone = safeHealthMessage
    ? row.login === "expired"
      ? "text-rec"
      : "text-warn"
    : TONE_TEXT[issueInfo.tone];

  const nextCheckText =
    checks.nextMode === "checking"
      ? tr("nextCheckChecking")
      : checks.nextMode === "countdown" && checks.nextSeconds != null
        ? tr("nextCheckIn", { seconds: checks.nextSeconds })
        : "—";

  const statusRows: Array<{ key: string; label: ReactNode; value: ReactNode }> = [
    {
      key: "login",
      label: tr("statusLogin"),
      value: <span className={TONE_TEXT[loginInfo.tone]}>{tr(loginInfo.key)}</span>,
    },
    {
      key: "monitor",
      label: tr("statusMonitor"),
      value: <span className={TONE_TEXT[monitorInfo.tone]}>{monitorText}</span>,
    },
    {
      key: "outcome",
      label: (
        <span className="inline-flex items-center gap-1">
          <span>{tr("statusOutcome")}</span>
          <InfoTip content={tr("monitorScopeNote")} label={tr("scopeLabel")} />
        </span>
      ),
      value: <span className={TONE_TEXT[outcomeDisplay.tone]}>{outcomeText}</span>,
    },
    {
      key: "last",
      label: tr("statusLastCheck"),
      value: checks.lastAt != null ? formatDateTime(checks.lastAt) : "—",
    },
    { key: "next", label: tr("statusNextCheck"), value: nextCheckText },
    {
      key: "batch",
      label: (
        <span className="inline-flex items-center gap-1">
          <span>{tr("statusBatch")}</span>
          <InfoTip content={tr("statusBatchNote")} label={tr("scopeLabel")} />
        </span>
      ),
      value: (
        <span title={tr("statusBatchNote")}>
          {tr("statusBatchValue", {
            count: nonNegativeCount(health.batchRooms),
          })}
        </span>
      ),
    },
    {
      key: "issue",
      label: tr("statusIssue"),
      value: (
        <span className={cx("whitespace-normal break-words", issueTone)}>{issueText}</span>
      ),
    },
  ];

  const countValue = (value: number) =>
    row.quality.count > 0 ? countText(value) : "—";
  const qualityBreakdown = [
    { key: "metricThrottled", value: countValue(row.quality.throttled) },
    { key: "metricFailed", value: countValue(row.quality.failed) },
    { key: "metricRetry", value: countValue(row.quality.retry) },
    { key: "metricUnknown", value: countValue(row.quality.unknown) },
  ];
  const provenance =
    row.quality.since != null
      ? row.quality.count > 0
        ? tr("metricsRange", {
            since: formatDateTime(row.quality.since),
            count: row.quality.count,
          })
        : tr("metricsRangeEmpty", { since: formatDateTime(row.quality.since) })
      : tr("metricsRangeUnknown");
  const hasActiveChecks = monitorHasActiveChecks(row.monitor, stale);

  return createPortal(
    <div className="fixed inset-0 z-50 flex justify-end">
      <button
        type="button"
        tabIndex={-1}
        aria-label={tr("detailClose")}
        onClick={() => onClose(true)}
        className="absolute inset-0 animate-fade-in bg-black/35 backdrop-blur-[2px]"
      />
      <aside
        ref={panelRef}
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        tabIndex={-1}
        className="relative flex h-full w-[min(468px,100vw)] max-w-full animate-sheet flex-col border-l border-line bg-surface shadow-pop outline-none"
      >
        <div className="shrink-0 border-b border-line px-5 pb-3 pt-4">
          <div className="flex items-start justify-between gap-3">
            <span
              className={cx(
                "min-w-0 text-caption font-medium",
                row.login === "expired"
                  ? "text-rec"
                  : row.login === "unknown" || row.login === "suspended"
                    ? "text-warn"
                    : TONE_TEXT[monitorInfo.tone],
              )}
            >
              {tr(loginInfo.key)} · {monitorText}
            </span>
            <div className="flex shrink-0 items-center gap-1">
              <button
                type="button"
                onClick={() => onClose(true)}
                aria-label={tr("detailClose")}
                title={tr("detailClose")}
                className="focus-ring flex h-7 w-7 shrink-0 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink"
              >
                <X size={15} strokeWidth={1.75} aria-hidden="true" />
              </button>
            </div>
          </div>
          <div className="mt-2 flex items-center gap-2.5">
            <PlatformMark platform={row.id} size="md" />
            <h2
              id={titleId}
              title={name}
              className="min-w-0 flex-1 truncate text-heading font-semibold leading-5 tracking-[-0.01em] text-ink"
            >
              {name}
            </h2>
          </div>
        </div>

        <div className="min-h-0 min-w-0 flex-1 space-y-4 overflow-x-hidden overflow-y-auto px-5 py-4">
          {notices.length > 0 ? (
            <div className="space-y-2">
              {notices.map((notice, index) => (
                <InlineAlert key={`${notice.tone}-${index}`} tone={notice.tone}>
                  <div className="text-caption font-semibold">{notice.title}</div>
                  <div className="mt-0.5 break-words text-caption leading-4.5">{notice.body}</div>
                </InlineAlert>
              ))}
            </div>
          ) : null}

          <section>
            <h3 className="text-caption font-semibold text-ink">{tr("sectionOverview")}</h3>
            <div className="mt-1.5 grid grid-cols-5 gap-1.5" title={roomsEquation}>
              {[
                { key: "metricRooms", value: countText(counts.total), title: tr("scopeRooms") },
                { key: "metricLive", value: countText(counts.live), title: tr("scopeLive") },
                {
                  key: "metricOffline",
                  value: countText(counts.offline),
                  title: tr("scopeOffline"),
                },
                {
                  key: "metricUnconfirmed",
                  value: countText(counts.unknown),
                  title: tr("scopeUnknown"),
                },
                { key: "metricPaused", value: countText(counts.paused), title: tr("scopePaused") },
              ].map((item) => (
                <div
                  key={item.key}
                  title={`${item.title} · ${roomsEquation}`}
                  className="min-w-0 rounded-card border border-line bg-surface px-1 py-2 text-center"
                >
                  <div className="truncate text-meta leading-4 text-faint">
                    {tr(item.key)}
                  </div>
                  <div className="tnum mt-0.5 text-heading font-semibold leading-5 text-ink">
                    {item.value}
                  </div>
                </div>
              ))}
            </div>
            {counts.unknown > 0 ? (
              singlePendingReason ? (
                <div
                  className="mt-2 min-w-0 rounded-card border border-line bg-surface px-2.5 py-1.5"
                  title={tr("pendingRoomsNote")}
                >
                  <div className="flex items-center justify-between gap-2 text-meta leading-4">
                    <span className="inline-flex shrink-0 items-center gap-1 text-ink-soft">
                      {tr("pendingReasonTitle")}
                      <InfoTip content={tr("pendingRoomsNote")} label={tr("scopeLabel")} />
                    </span>
                    <span className="min-w-0 break-words text-right text-muted">
                      {pendingReasonText}
                    </span>
                  </div>
                </div>
              ) : (
                <div className="mt-2 min-w-0 rounded-card border border-line bg-surface px-2.5 py-2">
                  <div className="text-meta font-medium leading-4 text-ink-soft">
                    {tr("pendingReasonTitle")}
                  </div>
                  <div
                    className="mt-0.5 break-words text-meta leading-4 text-muted"
                    title={pendingReasonText}
                  >
                    {pendingReasonText}
                  </div>
                  <p className="mt-0.5 break-words text-meta leading-4 text-faint">
                    {tr("pendingRoomsNote")}
                  </p>
                </div>
              )
            ) : null}

            <div className="mt-3">
              <div className="flex items-center justify-between gap-2">
                <div className="flex min-w-0 items-center gap-1">
                  <h4 className="truncate text-caption font-semibold text-ink-soft">
                    {tr("recTitle")}
                  </h4>
                  <InfoTip
                    content={
                      row.recording.unavailable
                        ? tr("recUnavailableDerivation")
                        : tr("recDerivation")
                    }
                    label={tr("scopeLabel")}
                  />
                </div>
                <span
                  className={cx(
                    "min-w-0 shrink-0 truncate text-caption font-medium",
                    row.recording.tone === "warn"
                      ? "text-warn"
                      : row.recording.tone === "ok"
                        ? "text-live"
                        : "text-faint",
                  )}
                  title={recShortLabel}
                >
                  {recShortLabel}
                </span>
              </div>
              {recBreakdown ? (
                <p className="mt-1 break-words text-caption leading-4.5 text-muted">
                  {recBreakdown}
                </p>
              ) : null}
            </div>
          </section>

          <section>
            <div className="flex items-baseline justify-between gap-2">
              <h3 className="text-caption font-semibold text-ink">{tr("sectionRooms")}</h3>
              <span className="shrink-0 text-meta text-faint">{tr("sectionRoomsSub")}</span>
            </div>
            {roomList.unavailable ? (
              <div className="mt-1.5 rounded-card border border-dashed border-line px-3 py-3 text-center text-caption text-warn">
                {tr("roomsUnavailable")}
              </div>
            ) : roomList.items.length === 0 ? (
              <div className="mt-1.5 rounded-card border border-dashed border-line px-3 py-3 text-center text-caption text-faint">
                {tr("roomsEmpty")}
              </div>
            ) : (
              <div className="mt-1.5 overflow-hidden rounded-card border border-line bg-surface">
                {visibleRooms.map((item) => {
                  const compactReason = singlePendingReason != null;
                  const stateText = roomStateItemText(item, (key) => tr(key), {
                    includeReason: !compactReason,
                  });
                  const stateFullText = compactReason
                    ? roomStateItemText(item, (key) => tr(key))
                    : stateText;
                  const routeText = routeLabel(item.route, (key) => tr(key));
                  const recordingText = item.recording
                    ? item.liveState === "live"
                      ? tr("roomRecordingActive")
                      : item.liveState === "offline"
                        ? tr("roomRecordingOffline")
                        : item.reason === "paused"
                          ? tr("roomRecordingPaused")
                          : tr("roomRecordingUnconfirmed")
                    : "";
                  const monitor = item.soopMonitor;
                  const schedule = monitor ? [
                    soopPeriodText(monitor, t),
                    monitor.lastCheckedAt && monitor.lastOutcome === "ok"
                      ? [t("monitor.lastChecked"), new Date(monitor.lastCheckedAt * 1000).toLocaleTimeString()].join(" ") : "",
                    monitor.inflight ? t("monitor.checking")
                      : [t("monitor.nextCheck"), t("monitor.inSeconds", { n: monitor.nextCheckInSecs })].join(" "),
                  ].filter(Boolean).join(" · ") : "";
                  const rowTitle = [
                    stateFullText,
                    schedule,
                    soopAccessText(item.soopAccess, t),
                    item.recording ? recordingText : "",
                    tr("roomRouteLabel", { route: routeText }),
                    item.checking ? tr("roomChecking") : "",
                    item.backoff ? tr("roomBackoff") : "",
                  ]
                    .filter(Boolean)
                    .join(" · ");
                  const stateTone =
                    item.liveState === "live"
                      ? "text-live"
                      : item.liveState === "offline" || item.reason === "paused"
                        ? "text-muted"
                        : "text-warn";
                  return (
                    <button
                      key={item.id}
                      type="button"
                      onClick={() => {
                        onClose(false);
                        onOpenRoom(item.id);
                      }}
                      aria-label={`${tr("roomsOpenAria", { name: item.label })} · ${rowTitle}`}
                      title={rowTitle}
                      className="flex w-full min-w-0 items-start gap-2 border-b border-line px-2.5 py-2 text-left transition-colors last:border-b-0 hover:bg-raised focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent"
                    >
                      <span className="min-w-0 flex-1">
                        <span className="flex min-w-0 items-center gap-1.5">
                          <span className="min-w-0 truncate text-caption font-medium text-ink">
                            {item.label}
                          </span>
                          {item.roomKey ? (
                            <span className="shrink-0 text-meta text-faint">{item.roomKey}</span>
                          ) : null}
                        </span>
                        <SoopAccess access={item.soopAccess} />
                        {schedule && <span className="mt-0.5 block text-meta text-muted">{schedule}</span>}
                        {item.title ? (
                          <span className="mt-0.5 block truncate text-meta text-muted" title={item.title}>
                            {item.title}
                          </span>
                        ) : null}
                        <span className="mt-0.5 flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 text-meta leading-4">
                          <span className={cx("font-medium", stateTone)}>{stateText}</span>
                          <span className="text-faint">
                            {tr("roomRouteLabel", { route: routeText })}
                          </span>
                          {item.recording ? (
                            <span
                              className={cx(
                                "font-medium",
                                item.liveState === "live" ? "text-rec" : "text-warn",
                              )}
                            >
                              {recordingText}
                            </span>
                          ) : null}
                          {item.checking ? (
                            <span className="text-accent-text">{tr("roomChecking")}</span>
                          ) : null}
                          {item.backoff ? (
                            <span className="text-warn">{tr("roomBackoff")}</span>
                          ) : null}
                        </span>
                      </span>
                      <ChevronRight
                        size={13}
                        className="mt-0.5 shrink-0 text-faint"
                        aria-hidden="true"
                      />
                    </button>
                  );
                })}
              </div>
            )}
            {!roomList.unavailable && roomList.items.length > visibleRooms.length ? (
              <div className="mt-1.5 flex flex-wrap items-center justify-between gap-2">
                <span className="text-meta text-faint">
                  {tr("roomsShown", {
                    shown: visibleRooms.length,
                    total: roomList.items.length,
                  })}
                </span>
                <Button
                  size="sm"
                  variant="secondary"
                  onClick={() =>
                    setRoomLimit((current) =>
                      nextVisibleCount(current, roomList.items.length, ROOM_LIST_PAGE),
                    )
                  }
                >
                  {tr("roomsShowMore", {
                    count: Math.min(
                      ROOM_LIST_PAGE,
                      roomList.items.length - visibleRooms.length,
                    ),
                  })}
                </Button>
              </div>
            ) : !roomList.unavailable && visibleRooms.length > 0 ? (
              <p className="mt-1 text-meta text-faint">
                {tr("roomsShown", {
                  shown: visibleRooms.length,
                  total: roomList.items.length,
                })}
              </p>
            ) : null}
          </section>

          <section>
            <div className="flex items-baseline justify-between gap-2">
              <h3 className="text-caption font-semibold text-ink">{tr("sectionAccount")}</h3>
              <span className="text-meta text-faint">{tr("sectionAccountReal")}</span>
            </div>
            <dl className="mt-1.5 rounded-card border border-line bg-surface px-2.5">
              {statusRows.map((item) => (
                <div
                  key={item.key}
                  className="flex items-start justify-between gap-3 border-b border-line py-1.5 text-caption last:border-b-0"
                >
                  <dt className="shrink-0 text-muted">{item.label}</dt>
                  <dd className="min-w-0 break-words text-right tabular-nums text-ink-soft">
                    {item.value}
                  </dd>
                </div>
              ))}
            </dl>
            <div className="mt-2 min-w-0 rounded-card border border-line bg-surface px-2.5 py-2">
              <div className="flex items-center gap-1 text-meta leading-4 text-faint">
                <span>{tr("routeMixTitle")}</span>
                <InfoTip
                  content={`${tr("routeMixTip")} ${tr("routeMixNote")}`}
                  label={tr("scopeLabel")}
                />
              </div>
              {routes.available ? (
                <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-meta leading-4 text-ink-soft">
                  {ROOM_ROUTES.map((route) => (
                    <span key={route} className="inline-flex items-center gap-1 whitespace-nowrap">
                      <span className="text-faint">{tr(ROOM_ROUTE_KEYS[route])}</span>
                      <span className="tnum font-medium text-ink">{routes.counts[route]}</span>
                    </span>
                  ))}
                </div>
              ) : (
                <p className="mt-1 break-words text-meta leading-4 text-faint">
                  {tr("routeUnavailable")}
                </p>
              )}
            </div>
          </section>

          <section>
            <div className="flex items-baseline justify-between gap-2">
              <div className="flex min-w-0 items-center gap-1">
                <h3 className="truncate text-caption font-semibold text-ink">
                  {tr("sectionQuality")}
                </h3>
                <InfoTip content={tr("metricsNote")} label={tr("scopeLabel")} />
              </div>
              <span className="text-meta text-faint">
                {row.quality.count > 0
                  ? tr("qualityAlertsTotal", { count: row.quality.alerts })
                  : "—"}
              </span>
            </div>
            <div className="mt-1.5 grid grid-cols-2 gap-2">
              <div className="min-w-0 rounded-card border border-line bg-surface px-2.5 py-2">
                <div className="flex items-center gap-1 text-meta leading-4 text-faint">
                  <span>{tr("metricRate")}</span>
                  <InfoTip content={tr("scopeRate")} label={tr("scopeLabel")} />
                </div>
                <div
                  className={cx(
                    "tnum mt-0.5 text-heading font-semibold leading-5",
                    row.quality.rate == null ? "text-faint" : "text-ink",
                  )}
                >
                  {formatPercent(row.quality.rate)}
                </div>
                <div
                  className="mt-0.5 truncate text-meta leading-4 text-faint"
                  title={
                    row.quality.count > 0
                      ? tr("metricRateSub", {
                          ok: row.quality.ok,
                          count: row.quality.count,
                        })
                      : tr("metricNoSamples")
                  }
                >
                  {row.quality.count > 0
                    ? tr("metricRateSub", {
                        ok: row.quality.ok,
                        count: row.quality.count,
                      })
                    : tr("metricNoSamples")}
                </div>
              </div>
              <div className="min-w-0 rounded-card border border-line bg-surface px-2.5 py-2">
                <div className="flex items-center gap-1 text-meta leading-4 text-faint">
                  <span>{tr("metricLatency")}</span>
                  <InfoTip content={tr("scopeLatency")} label={tr("scopeLabel")} />
                </div>
                <div
                  className={cx(
                    "tnum mt-0.5 text-heading font-semibold leading-5",
                    row.quality.latencyMs == null ? "text-faint" : "text-ink",
                  )}
                >
                  {formatLatency(row.quality.latencyMs)}
                </div>
                <div className="mt-0.5 truncate text-meta leading-4 text-faint" title={tr("metricLatencySub")}>
                  {tr("metricLatencySub")}
                </div>
              </div>
            </div>
            <div className="mt-2 rounded-card border border-line bg-surface px-2.5 py-2">
              <div className="flex items-center gap-1 text-meta leading-4 text-faint">
                <span>{tr("qualityBreakdown")}</span>
                <InfoTip content={tr("scopeAlerts")} label={tr("scopeLabel")} />
              </div>
              <div className="mt-1.5 grid grid-cols-4 gap-2">
                {qualityBreakdown.map((item) => (
                  <div key={item.key} className="min-w-0 text-center">
                    <div
                      className="truncate text-meta leading-4 text-faint"
                      title={tr(item.key)}
                    >
                      {tr(item.key)}
                    </div>
                    <div
                      className={cx(
                        "tnum mt-0.5 text-body font-semibold leading-4",
                        item.value === "—" ? "text-faint" : "text-ink",
                      )}
                    >
                      {item.value}
                    </div>
                  </div>
                ))}
              </div>
            </div>
            <div className="mt-1.5 space-y-0.5 break-words text-meta leading-4 text-faint">
              <div>{provenance}</div>
              {!hasActiveChecks ? (
                <div className="text-muted">{tr("metricsInactiveNote")}</div>
              ) : null}
            </div>
          </section>

          <section>
            <div className="flex items-center justify-between gap-2">
              <div className="flex min-w-0 items-center gap-1">
                <h3
                  className="truncate text-caption font-semibold text-ink"
                  title={tr("trendTitle")}
                >
                  {tr("trendTitle")}
                </h3>
                <InfoTip content={tr("scopeTrend")} label={tr("scopeLabel")} />
              </div>
              <span className="tnum shrink-0 text-meta text-faint">
                {trend.latest != null
                  ? tr("trendNow", { current: trend.latest, peak: trend.peak ?? 0 })
                  : tr("trendEmpty")}
              </span>
            </div>
            <div className="mt-1.5 rounded-card border border-line bg-surface px-2.5 py-2">
              {shape === "empty" ? (
                <div className="flex h-16 items-center justify-center rounded-ctl border border-dashed border-line text-caption text-faint">
                  {tr("trendEmpty")}
                </div>
              ) : shape === "flat" ? (
                <div
                  role="img"
                  aria-label={trendLabel}
                  className="flex h-16 items-center justify-center gap-2 rounded-ctl border border-line text-caption text-muted"
                >
                  <span aria-hidden="true" className="inline-block h-px w-5 shrink-0 bg-line-strong" />
                  <span>
                    {trendAllZero
                      ? tr("trendFlatZero")
                      : trend.sampleCount <= 1
                        ? tr("trendSingleSample")
                        : tr("trendAccumulating")}
                  </span>
                </div>
              ) : (
                <>
                  <svg
                    className="h-16 w-full overflow-visible"
                    viewBox={`0 0 ${W} ${H}`}
                    preserveAspectRatio="none"
                    role="img"
                    aria-label={trendLabel}
                  >
                    <line
                      className="pov-chart-grid"
                      x1="0"
                      y1={yOf(yMax).toFixed(2)}
                      x2={W}
                      y2={yOf(yMax).toFixed(2)}
                    />
                    <line
                      className="pov-chart-grid"
                      x1="0"
                      y1={yOf(yMax / 2).toFixed(2)}
                      x2={W}
                      y2={yOf(yMax / 2).toFixed(2)}
                    />
                    <line
                      className="pov-chart-grid"
                      x1="0"
                      y1={bottom}
                      x2={W}
                      y2={bottom}
                    />
                    {chartSegments.map((segment, index) =>
                      segment.area ? (
                        <path
                          key={`area-${index}`}
                          className="pov-chart-area"
                          d={segment.area}
                        />
                      ) : null,
                    )}
                    {chartSegments.map((segment, index) =>
                      segment.points.length > 1 ? (
                        <path
                          key={`line-${index}`}
                          className="pov-chart-line"
                          d={segment.line}
                        />
                      ) : (
                        <line
                          key={`point-${index}`}
                          className="pov-chart-line"
                          x1={(segment.points[0].x - 2).toFixed(2)}
                          x2={(segment.points[0].x + 2).toFixed(2)}
                          y1={segment.points[0].y.toFixed(2)}
                          y2={segment.points[0].y.toFixed(2)}
                        />
                      ),
                    )}
                    {showLatestChartDot && latestChartPoint ? (
                      <circle
                        className="pov-chart-dot"
                        cx={latestChartPoint.x.toFixed(2)}
                        cy={latestChartPoint.y.toFixed(2)}
                        r={2.3}
                      />
                    ) : null}
                  </svg>
                  <div className="mt-1 flex justify-between text-meta leading-4 tabular-nums text-faint">
                    <span>{trendStartText}</span>
                    <span>
                      {formatClock((trend.rangeStart + trendSpanMs / 2) / 1000)}
                    </span>
                    <span>
                      {trendEndText} · {tr("trendAxisLatest")}
                    </span>
                  </div>
                </>
              )}
              {trendRangeText ? (
                <p className="mt-1 break-words text-meta leading-4 tabular-nums text-faint">
                  {trendRangeText}
                </p>
              ) : null}
              {stale ? (
                <p className="mt-1.5 text-meta leading-4 text-warn">{tr("trendStaleNote")}</p>
              ) : null}
            </div>
          </section>

          <section>
            <div className="flex items-baseline justify-between gap-2">
              <h3 className="text-caption font-semibold text-ink">{tr("sectionRelated")}</h3>
              <span className="text-meta text-faint">
                {tr("relatedCounts", {
                  active: related.active,
                  queued: related.queued,
                  history: related.history,
                })}
              </span>
            </div>
            {relatedItems.length === 0 ? (
              <div className="mt-1.5 rounded-card border border-dashed border-line px-3 py-3 text-center text-caption text-faint">
                {tr("relatedEmpty")}
              </div>
            ) : (
              <>
                <div className="mt-1.5 overflow-hidden rounded-card border border-line bg-surface">
                  {relatedItems.map(({ run }) => {
                    const runViews = viewsUnavailable ? {} : views;
                    const status = runStatus(t, run, recordingForRun(run, runViews));
                    const host = run.room?.hostName || run.room?.title || tr("relatedNoRoom");
                    const title = run.room?.title || host;
                    const size =
                      run.bytes > 0 ? formatBytes(run.bytes) : tr("relatedSizePending");
                    return (
                      <button
                        key={run.id}
                        type="button"
                        onClick={() => {
                          onClose(false);
                          onOpenRun(run.id);
                        }}
                        aria-label={tr("relatedAria", { host, title })}
                        className="flex w-full min-w-0 items-center gap-2 border-b border-line px-2.5 py-2 text-left transition-colors last:border-b-0 hover:bg-raised focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-accent"
                      >
                        <PlatformMark platform={run.room?.platform ?? row.id} size="sm" />
                        <span className="min-w-0 flex-1">
                          <span className="flex min-w-0 items-center gap-1.5">
                            <span
                              className="max-w-[45%] shrink-0 truncate text-caption font-medium text-ink"
                              title={host}
                            >
                              {host}
                            </span>
                            <span
                              className="min-w-0 flex-1 truncate text-meta text-muted"
                              title={title}
                            >
                              {title}
                            </span>
                          </span>
                          <span className="mt-0.5 block truncate text-meta tabular-nums text-faint">
                            {tr("relatedDuration", { duration: formatDuration(run.durationMs) })}
                            {" · "}
                            {tr("relatedSize", { size })}
                          </span>
                        </span>
                        <span
                          className={cx(
                            "shrink-0 text-meta font-medium",
                            RUN_TONE_TEXT[status.tone] ?? "text-muted",
                          )}
                          title={status.detail}
                        >
                          {status.label}
                        </span>
                        <ChevronRight
                          size={13}
                          className="shrink-0 text-faint"
                          aria-hidden="true"
                        />
                      </button>
                    );
                  })}
                </div>
                {related.items.length > relatedItems.length ? (
                  <div className="mt-1.5 flex flex-wrap items-center justify-between gap-2">
                    <span className="text-meta text-faint">
                      {tr("relatedShown", {
                        shown: relatedItems.length,
                        total: related.items.length,
                      })}
                    </span>
                    <Button
                      size="sm"
                      variant="secondary"
                      onClick={() =>
                        setRelatedLimit((current) =>
                          nextVisibleCount(current, related.items.length, RELATED_LIST_PAGE),
                        )
                      }
                    >
                      {tr("relatedShowMore", {
                        count: Math.min(
                          RELATED_LIST_PAGE,
                          related.items.length - relatedItems.length,
                        ),
                      })}
                    </Button>
                  </div>
                ) : null}
              </>
            )}
          </section>
        </div>

        <div className="flex shrink-0 flex-wrap items-center justify-end gap-2 border-t border-line bg-surface px-5 py-3">
          <Button
            size="sm"
            variant="secondary"
            onClick={() => {
              onClose(false);
              onOpenAccount(row.id);
            }}
          >
            {tr("actionAccount")}
          </Button>
          <Button
            size="sm"
            variant={filterActive ? "primary" : "secondary"}
            onClick={() => {
              onFilter(filterActive ? null : row.id);
              onClose(true);
            }}
          >
            {tr(filterActive ? "actionClearFilter" : "actionFilter")}
          </Button>
        </div>
      </aside>
    </div>,
    document.body,
  );
}
