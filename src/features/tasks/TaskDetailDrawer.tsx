import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent as ReactKeyboardEvent, type MouseEvent as ReactMouseEvent, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { ChevronDown, X } from "lucide-react";
import { Button, Chip, cx } from "../../components/ui/Controls";
import InlineEmpty from "../../components/ui/InlineEmpty";
import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";
import type { RunView } from "../../lib/bindings/RunView";
import type { TaskEvent } from "../../lib/bindings/TaskEvent";
import type { TaskView } from "../../lib/bindings/TaskView";
import type { RecordingReport } from "../../lib/ipc";
import { activateFocusTrap } from "../../lib/focusTrap";
import { sanitizeDisplayText } from "../../lib/describeError";
import { formatTaskFailureDisplay } from "./taskEventText";
import { layerHandlesKey } from "../../lib/keyboard";
import { lineText, qualityText } from "../../lib/platformText";
import { recordingCodecLabel, sourceFormatLabel } from "../../lib/codecSupport";
import { formatActualLineLabel } from "../monitor/roomMediaSpec";
import { useTaskDurationMs } from "../monitor/useTaskDuration";
import { recordingTaskId } from "../monitor/liveDuration";
import { mediaSpecLabel } from "../recording/mediaSpec";
import { formatRecordingReport, reportIdForRun } from "../recording/recordingReport";
import { datetime as formatTime, clockMs } from "../recording/recordingTime";
import { StatusLabel, STATUS_TEXT, WaitingRemaining } from "../recording/RecordingStatus";
import {
  displayRunEnd,
  formatRunDiagnostics,
  mergeRunKind,
  resolveClipDisplayState,
  resolveClipMediaSpec,
  resolveRunMediaSpec,
} from "./mergePresentation";
import {
  recordingQualityState,
  recordingWaiting,
  runStatus,
  stateLabel,
  taskStatus,
} from "./runStatus";
import {
  ACTIVE_RUN_STATES,
  MergeKindBadge,
  StageRail,
  TaskMessage,
  TaskSpec,
  Avatar,
  canCancel,
  clipOrdinal,
  clipText,
  failedFinalizeTask,
  failedTask,
  formatBytes,
  formatClock,
  formatDuration,
  localizedTaskText,
  platformName,
  progressOf,
  queuedTask,
  recordingQualityName,
  stageLabel,
  taskDetailLabel,
  taskKindLabel,
  taskMessageTranslator,
  taskRestoreCopy,
} from "./TaskPresentation";
import {
  TASK_DETAIL_TABS,
  centeredTimelineScrollTop,
  clipRegistrationPending,
  currentAutoPost,
  detailClipDenominator,
  detailContextStart,
  detailFilePath,
  detailFilePathValue,
  detailPrimaryTime,
  detailRunRef,
  detailTimelineSource,
  initialEventHint,
  isRecordingSnapshotMissing,
  isRetryableFailureState,
  knownProgressPercent,
  latestTimelineScrollTop,
  qualityStateNoticeKey,
  recordingFieldsMissingKey,
  restoredTimelineScrollTop,
  resultTimeline,
  retryActionLabelKey,
  retryableFailedTasks,
  retryableTaskAllowed,
  validQueuedAt,
  type TaskDetailTab,
} from "./taskDetail.ts";
import { isTaskCancelBusy, isTaskRetryBusy } from "./taskActionFlow.ts";
import { stageTimeline, stageTimeRange, timelineEventRows } from "./stageTimeline";
import { resolveRowActionTrigger } from "./taskRowAction.ts";

function drawerActionClick(handler: (trigger: HTMLElement) => void) {
  return (event: ReactMouseEvent<HTMLButtonElement>) => {
    const trigger = resolveRowActionTrigger(event);
    if (trigger) handler(trigger);
  };
}

export type TaskDetailDrawerProps = {
  run: RunView;
  recording: RecordingInfo | null;
  report?: RecordingReport | null;
  events: TaskEvent[];
  eventsHasMore: boolean;
  eventsLoading: boolean;
  eventsLoadingMore: boolean;
  eventsError: boolean;
  onLoadEarlier: () => Promise<boolean>;
  /** 用户为查看更早历史暂停自动轮询时显示紧凑说明与「回到最新」入口。 */
  eventsOlderPinned?: boolean;
  eventsLoadingLatest?: boolean;
  eventsLatestError?: boolean;
  /** 每次成功回到最新递增，仅用于触发定位到最新，不参与首次事件检索定位。 */
  eventsLatestRevision?: number;
  onLoadLatest?: () => void | Promise<unknown>;
  busy: boolean;
  /** 逐任务锁键，用于多片段/同场多失败时只禁用正在操作的那一项。 */
  busyKeys?: ReadonlySet<string>;
  /** 快照过期时所有动作禁用。 */
  stale?: boolean;
  canOpenFiles: boolean;
  onClose: () => void;
  onCancel: (task: TaskView, trigger?: HTMLElement | null) => void;
  onRetry: (task: TaskView, trigger?: HTMLElement | null) => void;
  onStopRecording: (trigger?: HTMLElement | null) => void;
  onOpenFiles: () => void;
  onCopy: () => void;
  initialTab?: "overview" | "timeline" | "segments" | "diagnostics";
  /** 从事件检索定位时传入命中事件 id；首次在时间线出现时仅滚动并突出一次。 */
  initialEventId?: number | null;
};

function detailTabLabel(t: (key: string) => string, tab: TaskDetailTab): string {
  switch (tab) {
    case "overview":
      return t("taskDetail.tabOverview");
    case "timeline":
      return t("taskDetail.tabTimeline");
    case "segments":
      return t("taskDetail.tabSegments");
    case "diagnostics":
      return t("taskDetail.tabDiagnostics");
  }
}

/// 报告说明沿用共享的 formatRecordingReport 文案与语义色，但任务详情内不使用装饰前导圆点。
function TaskReportNotice({
  report,
  className,
}: {
  report?: RecordingReport | null;
  className?: string;
}) {
  const { t } = useTranslation();
  const translate = (key: string, params?: Record<string, string>) =>
    params ? t(key, params) : t(key);
  const lines = formatRecordingReport(report, translate, {
    detail: true,
    localizeQuality: (value) => qualityText(value),
    localizeLine: (value) => lineText(value),
  });
  if (lines.length === 0) return null;
  return (
    <div
      role="status"
      className={cx(
        "min-w-0 rounded-card border border-line bg-raised/40 px-3 py-2 text-caption leading-5",
        className,
      )}
    >
      <div className="space-y-1">
        {lines.map((line, index) => (
          <p
            key={`${line.kind}-${index}`}
            className={cx(
              "min-w-0 wrap-anywhere",
              line.kind === "summary"
                ? "font-medium text-ink-soft"
                : line.tone === "warn"
                  ? "text-warn"
                  : line.tone === "info"
                    ? "font-medium text-accent-text"
                    : "text-muted",
            )}
          >
            {line.text}
          </p>
        ))}
      </div>
    </div>
  );
}

function eventStateTone(state: string): string {
  switch (state) {
    case "done":
      return "text-live";
    case "failed":
      return "text-rec";
    case "partial":
    case "interrupted":
    case "cancelled":
      return "text-warn";
    case "running":
    case "active":
      return "text-accent-text";
    default:
      return "text-faint";
  }
}

function DetailField({
  label,
  value,
  muted = false,
  first = false,
}: {
  label: string;
  value: ReactNode;
  muted?: boolean;
  first?: boolean;
}) {
  return (
    <div className={cx("flex items-start gap-3 px-3 py-2", !first && "border-t border-line")}>
      <span className="w-[96px] shrink-0 wrap-anywhere text-meta text-faint">{label}</span>
      <span
        className={cx(
          "min-w-0 flex-1 wrap-anywhere text-right text-caption",
          muted ? "text-faint" : "text-ink-soft",
        )}
      >
        {value}
      </span>
    </div>
  );
}

export default function TaskDetailDrawer({
  run,
  recording,
  report,
  events,
  eventsHasMore,
  eventsLoading,
  eventsLoadingMore,
  eventsError,
  onLoadEarlier,
  eventsOlderPinned = false,
  eventsLoadingLatest = false,
  eventsLatestError = false,
  eventsLatestRevision = 0,
  onLoadLatest,
  busy,
  busyKeys,
  stale = false,
  canOpenFiles,
  onClose,
  onCancel,
  onRetry,
  onStopRecording,
  onOpenFiles,
  onCopy,
  initialTab = "overview",
  initialEventId = null,
}: TaskDetailDrawerProps) {
  const { t, i18n } = useTranslation();
  const language = i18n.resolvedLanguage ?? i18n.language;
  const [tab, setTab] = useState<TaskDetailTab>(initialTab);
  const tabsId = useId();
  const cancelTask = canCancel(run);
  const autoPost = currentAutoPost(run);
  const postClip = autoPost && clipOrdinal(t, autoPost.task);
  const pendingClips = clipRegistrationPending(run);
  const status = autoPost ? taskStatus(t, autoPost.task.state) : runStatus(t, run, recording);
  const durationMs = useTaskDurationMs(recording, run.durationMs);
  const restore = taskRestoreCopy(t, recording);
  const waiting = recordingWaiting(recording);
  const qualityState = recordingQualityState(recording);
  const qualityNoticeKey = qualityStateNoticeKey(qualityState, waiting);
  const primaryTime = detailPrimaryTime({
    runStage: run.stage,
    runStartedAt: run.startedAt,
    runEndedAt: displayRunEnd(run),
    recordingStartedAt: recording?.startedAt,
    active: ACTIVE_RUN_STATES.has(run.state),
  });
  const contextStart = detailContextStart({
    runStage: run.stage,
    primaryKind: primaryTime.kind,
    primaryValue: primaryTime.value,
    runStartedAt: run.startedAt,
  });
  const targetQualityLabel = recording ? recordingQualityName(recording, true) : t("monitor.pendingValue");
  const actualLineLabel = recording
    ? formatActualLineLabel(recording.line, t, lineText)
    : t("monitor.pendingValue");
  const actualCodecLabel = recording
    ? recordingCodecLabel(recording.codec) || t("monitor.pendingValue")
    : t("monitor.pendingValue");
  const actualFormatLabel = recording
    ? sourceFormatLabel(recording.sourceFormat) || t("monitor.pendingValue")
    : t("monitor.pendingValue");
  let qualityStateNotice: string | null = null;
  if (recording && qualityState && qualityNoticeKey) {
    const target = recordingQualityName(recording, true);
    const actual = recordingQualityName(recording, false);
    if (qualityState === "lower") {
      qualityStateNotice = t("monitor.qualityState.lower", { target, actual });
    } else if (qualityState === "higher") {
      qualityStateNotice = t("monitor.qualityState.higher", { target, actual });
    } else if (qualityState === "deferred") {
      qualityStateNotice = t("monitor.qualityState.deferred", { target, actual });
    } else {
      const rawPreferred = recording.savedLine?.trim() ?? "";
      const preferred =
        !rawPreferred || rawPreferred.toLowerCase() === "auto"
          ? t("monitor.lineAuto")
          : formatActualLineLabel(rawPreferred, t, lineText);
      qualityStateNotice = t("monitor.qualityState.alternate", {
        quality: actual,
        line: formatActualLineLabel(recording.line, t, lineText),
        preferred,
      });
    }
  }
  const runSpec = run.stage === "starting" ? {} : resolveRunMediaSpec(run, recording);
  const isMergeOutput = run.mediaKind === "merge" || mergeRunKind(run) === "output";
  const detailClips = Array.isArray(run.clips) ? run.clips : [];
  const clipDenominator = detailClipDenominator(run);
  const hasRecordingContext =
    !isMergeOutput &&
    (recording != null ||
      run.mediaKind === "recording" ||
      detailClips.length > 0 ||
      run.tasks.some((task) => task.kind === "record") ||
      run.stages.some(
        (stage) => stage.key === "record" || stage.key === "fallback" || stage.key === "finalize",
      ));
  const showRecordingFields = hasRecordingContext && recording != null;
  const showRecordingFieldsNote = hasRecordingContext && recording == null;
  const recordingFieldsNote = t(
    recordingFieldsMissingKey({ runState: run.state, runStage: run.stage }),
  );
  const detailFile = detailFilePath({
    recording,
    stages: run.stages,
    clipCount: detailClips.length,
  });
  const retryTask = failedTask(run);
  const retryFinalizeTask = failedFinalizeTask(run);
  const retryableTasks = retryableFailedTasks(run);
  const failedTaskCount = run.tasks.filter((task) =>
    isRetryableFailureState(task.state),
  ).length;
  // 同场出现多个失败任务时把重试入口放回各任务行/概览失败区，底栏只保留单任务简单入口。
  const showRetrySection = retryableTasks.length > 1 || failedTaskCount > 1;
  const retryableTaskIds = new Set(retryableTasks.map((task) => task.id));
  const nonRetryableFailedTasks = showRetrySection
    ? run.tasks.filter(
        (task) =>
          (task.state === "failed" || task.state === "interrupted") &&
          !retryableTaskIds.has(task.id),
      )
    : [];
  // 单项失败时概览也给出统一问题短句与下一步，避免点进详情看不见失败原因。
  const singleOverviewFailure =
    !showRetrySection
      ? retryFinalizeTask ??
        retryTask ??
        run.tasks
          .filter((task) => task.state === "failed" || task.state === "interrupted")
          .sort((a, b) => (b.finishedAt ?? b.startedAt) - (a.finishedAt ?? a.startedAt))
          .at(0) ??
        null
      : null;
  const singleOverviewRetryable = singleOverviewFailure
    ? retryableTaskAllowed(run, singleOverviewFailure) && retryableTasks.length === 1
    : false;
  const stopBusy = stale || (busyKeys ? busyKeys.has(`stop:${run.id}`) : busy);
  const cancelBusy =
    stale ||
    (busyKeys && cancelTask ? isTaskCancelBusy(cancelTask, busyKeys) : busy);
  const retryBusyFor = (task: TaskView) =>
    stale || (busyKeys ? isTaskRetryBusy(task, busyKeys) : busy);
  const retryFooterLabel = (task: TaskView) => {
    const clip = clipText(t, task);
    const action = t(retryActionLabelKey(task));
    return clip ? `${action} · ${clip}` : action;
  };
  const reportId = reportIdForRun(run, recording);
  const overallProgress = autoPost ? autoPost.percent : progressOf(run);
  const queuedRunTask = autoPost?.task.state === "queued" ? autoPost.task : queuedTask(run);
  const queuedRunAt = validQueuedAt(queuedRunTask?.queuedAt);
  const queuedRunProgress = knownProgressPercent(queuedRunTask?.percent);
  const queuedKind = queuedRunTask ? taskKindLabel(t, queuedRunTask) : t("tasks.stateQueued");
  const queuedDetailLabel = queuedRunTask ? taskDetailLabel(t, language, queuedRunTask) : null;
  const queuedReason = queuedRunTask
    ? localizedTaskText(t, language, queuedRunTask.message) ||
      (queuedDetailLabel && queuedDetailLabel !== queuedKind ? queuedDetailLabel : null)
    : null;
  const runRef = detailRunRef(run, t);

  // 用户从事件检索定位时可能带着 timeline 进入；同一组件切换任务时同步回初始分组。
  useEffect(() => {
    setTab(initialTab);
    setShowEvents(false);
  }, [initialTab, run.id]);

  // 时间线窗口最多保留 2000 条：加载更早超过上限后会等长替换并改变首项 ID，
  // 因此锚点恢复依赖真实首项 ID 而不是仅依赖事件条数；只在插入更早页时
  // 记录并恢复滚动位置，避免用户刚翻上去就被新内容顶回底部。
  // 列表项保持真实布局高度（不做 content-visibility 估算），长消息定位滚动才准确。
  const timelineScrollRef = useRef<HTMLDivElement | null>(null);
  const panelRef = useRef<HTMLElement | null>(null);
  // 记录当前最上面一条事件在视口中的位置，而不是只记 scrollHeight：
  // 运行中的 Run 可能在加载更早页的同时从底部追加新事件，单看高度会把视口带偏。
  const timelineAnchor = useRef<{ id: number; top: number; offset: number } | null>(null);
  const locatedEventRef = useRef<{ runId: string; eventId: number } | null>(null);
  // 渲染用状态镜像：已成功定位的事件被 2000 条窗口换出后不再显示缺失提示；
  // effect 仍用 ref 防止重复滚动，避免在渲染中读取 ref。
  const [locatedEvent, setLocatedEvent] = useState<{ runId: string; eventId: number } | null>(
    null,
  );
  const resultEvents = useMemo(() => resultTimeline(run), [run]);
  const resultTaskById = useMemo(
    () => new Map(run.tasks.map((task) => [task.id, task])),
    [run.tasks],
  );
  // 只对“已结束且确实没有事件”的 Run 回退，运行中或加载中/加载失败时保持原提示。
  const timelineSource = detailTimelineSource({
    activeRun: ACTIVE_RUN_STATES.has(run.state),
    eventsCount: events.length,
    loading: eventsLoading,
    error: eventsError,
    summaryCount: resultEvents.length,
  });
  const usingResultEvents = timelineSource === "resultSummary";
  const [showEvents, setShowEvents] = useState(false);
  const timelineRows = useMemo(
    () => tab === "timeline" ? stageTimeline(run, events, eventsHasMore, eventsOlderPinned) : [],
    [tab, run, events, eventsHasMore, eventsOlderPinned],
  );
  // 检索跳转只展示命中的一条。完整事件列表按需挂载，进度上报不再不断加长抽屉。
  const sourceEvents = usingResultEvents ? resultEvents : events;
  const visibleTimeline = timelineEventRows(sourceEvents, showEvents, usingResultEvents ? null : initialEventId);
  const eventAlreadyLocated =
    initialEventId != null &&
    locatedEvent?.runId === run.id &&
    locatedEvent.eventId === initialEventId;
  const missingEventHint = initialEventHint({
    initialEventId,
    eventIds: events.map((event) => event.id),
    loading: eventsLoading,
    error: eventsError,
    loadingMore: eventsLoadingMore,
    hasMore: eventsHasMore,
    fallbackEvents: usingResultEvents,
    alreadyLocated: eventAlreadyLocated,
  });
  const repair = events.find((event) => event.stage === "internal_repair");
  const firstEventId = events[0]?.id ?? null;
  const loadOlder = async () => {
    const element = timelineScrollRef.current;
    const first = events[0];
    const row =
      element && first
        ? element.querySelector<HTMLElement>(`[data-event-id="${first.id}"]`)
        : null;
    timelineAnchor.current =
      element && first && row
        ? { id: first.id, top: element.scrollTop, offset: row.offsetTop }
        : null;
    if (!(await onLoadEarlier())) timelineAnchor.current = null;
  };
  useLayoutEffect(() => {
    const anchor = timelineAnchor.current;
    const element = timelineScrollRef.current;
    if (!anchor || !element) return;
    timelineAnchor.current = null;
    const row = element.querySelector<HTMLElement>(`[data-event-id="${anchor.id}"]`);
    if (row) element.scrollTop = restoredTimelineScrollTop(anchor, row.offsetTop);
    // 依赖真实首项 ID：窗口满 2000 条后等长替换也会让首项变化，必须恢复锚点。
  }, [firstEventId]);

  useLayoutEffect(() => {
    timelineAnchor.current = null;
    timelineScrollRef.current?.scrollTo({ top: 0 });
  }, [tab, run.id]);

  // 命中事件第一次真正出现在时间线时滚动到视口中部；只执行一次，之后用户滚动和加载更早的锚点恢复不受影响。
  useLayoutEffect(() => {
    if (tab !== "timeline" || initialEventId == null) return;
    const located = locatedEventRef.current;
    if (located?.runId === run.id && located.eventId === initialEventId) return;
    const element = timelineScrollRef.current;
    if (!element) return;
    const row = element.querySelector<HTMLElement>(`[data-event-id="${initialEventId}"]`);
    if (!row) return;
    const containerRect = element.getBoundingClientRect();
    const rowRect = row.getBoundingClientRect();
    const rowTop = rowRect.top - containerRect.top + element.scrollTop;
    element.scrollTop = centeredTimelineScrollTop({
      viewportHeight: element.clientHeight,
      rowTop,
      rowHeight: rowRect.height,
      scrollHeight: element.scrollHeight,
    });
    locatedEventRef.current = { runId: run.id, eventId: initialEventId };
    setLocatedEvent({ runId: run.id, eventId: initialEventId });
  }, [tab, initialEventId, events, run.id, showEvents]);

  // 只有用户主动点击「回到最新」成功后才递增 revision；挂载时记录初值，
  // 避免新开抽屉或事件搜索首次定位被误滚动到最新。
  // 回包到达时若用户在概览/诊断等其它页签，不能滚动共享容器或消耗 revision；
  // 等切回时间线时再消费并滚动一次到底部。
  const latestTimelineRevisionRef = useRef(eventsLatestRevision);
  useLayoutEffect(() => {
    if (tab !== "timeline") return;
    if (eventsLatestRevision === latestTimelineRevisionRef.current) return;
    const element = timelineScrollRef.current;
    if (!element) return;
    latestTimelineRevisionRef.current = eventsLatestRevision;
    timelineAnchor.current = null;
    element.scrollTop = latestTimelineScrollTop(element.scrollHeight, element.clientHeight);
  }, [eventsLatestRevision, tab, run.id]);

  useEffect(() => {
    const panel = panelRef.current;
    if (!panel) return;
    // 来源焦点由 TasksPage 跨重建统一记录并按入口归还；这里只负责模态层与键盘陷阱。
    const release = activateFocusTrap(panel);
    panel.focus({ preventScroll: true });
    return () => {
      release();
    };
  }, []);

  useEffect(() => {
    const handler = (event: KeyboardEvent) => {
      if (layerHandlesKey(event, panelRef.current)) return;
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        onClose();
      }
    };
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, [onClose]);

  const diagnosticsText = useMemo(() => {
    const reportLines = formatRecordingReport(report, taskMessageTranslator(t), {
      detail: true,
      localizeQuality: qualityText,
      localizeLine: lineText,
    }).map((line) => line.text);
    return formatRunDiagnostics(run, {
      formatTime,
      formatDuration,
      formatSpec: mediaSpecLabel,
      localizeQuality: qualityText,
      localizeLine: lineText,
      missingLineLabel: t("monitor.lineNameUnavailable"),
      localizeCodec: recordingCodecLabel,
      localizeFormat: sourceFormatLabel,
      recording,
      reportLines,
    });
  }, [recording, report, run, t]);

  const handleTabKeyDown = (event: ReactKeyboardEvent<HTMLButtonElement>, key: TaskDetailTab) => {
    const index = TASK_DETAIL_TABS.indexOf(key);
    let next: TaskDetailTab | null = null;
    if (event.key === "ArrowRight") {
      next = TASK_DETAIL_TABS[(index + 1) % TASK_DETAIL_TABS.length];
    } else if (event.key === "ArrowLeft") {
      next = TASK_DETAIL_TABS[(index - 1 + TASK_DETAIL_TABS.length) % TASK_DETAIL_TABS.length];
    } else if (event.key === "Home") {
      next = TASK_DETAIL_TABS[0];
    } else if (event.key === "End") {
      next = TASK_DETAIL_TABS[TASK_DETAIL_TABS.length - 1];
    }
    if (!next) return;
    event.preventDefault();
    setTab(next);
    document.getElementById(`${tabsId}-tab-${next}`)?.focus();
  };

  const recordingSnapshotMissing = isRecordingSnapshotMissing({
    runState: run.state,
    runStage: run.stage,
    hasRecording: recording != null,
  });
  const hasStatusStrip =
    Boolean(autoPost) ||
    Boolean(status.detail) ||
    recordingSnapshotMissing ||
    Boolean(qualityStateNotice) ||
    (run.state === "running" && run.stage !== run.state) ||
    recording?.deadlineMs != null;
  const hasNotices = Boolean(repair?.message || restore || (reportId && report));
  const hostLabel = run.room?.hostName || run.room?.title || t("tasks.detailNoRoom");
  const runStateLabel = t("tasks.runState", { state: status.label });
  const platformLine = `${platformName(t, run.room?.platform)} · ${run.room?.roomKey ?? "—"}`;
  const qualityStateWarn = qualityState !== "alternate";
  const hasSpecCard = Boolean(runSpec);

  return createPortal(
    <div className="fixed inset-0 z-50 flex justify-end">
      <button
        type="button"
        tabIndex={-1}
        aria-label={t("tasks.close")}
        onClick={onClose}
        className="absolute inset-0 animate-fade-in bg-black/35 backdrop-blur-[2px]"
      />
      <aside
        ref={panelRef}
        data-task-detail-drawer={run.id}
        data-task-id={recording ? recordingTaskId(recording) : undefined}
        role="dialog"
        aria-modal="true"
        aria-label={t("tasks.detailOpen")}
        tabIndex={-1}
        className="relative flex h-full max-h-full min-h-0 w-[min(448px,94vw)] animate-sheet flex-col overflow-hidden border-l border-line bg-surface shadow-pop outline-none"
      >
        <div className="flex shrink-0 items-start justify-between gap-3 border-b border-line px-5 py-4">
          <div className="min-w-0 flex-1">
            <div className="flex min-w-0 items-center gap-2">
              <div className="flex min-w-0 flex-1 flex-wrap items-center gap-2">
                <span
                  className={cx("min-w-0 truncate text-body font-medium", STATUS_TEXT[status.tone])}
                  title={runStateLabel}
                >
                  {runStateLabel}
                </span>
                <MergeKindBadge run={run} />
                {recording && !waiting && qualityState === "lower" ? (
                  <Chip size="sm" tone="warn" title={qualityStateNotice ?? t("tasks.tagDowngraded")}>
                    {t("tasks.tagDowngraded")}
                  </Chip>
                ) : null}
              </div>
              <Button size="sm" variant="ghost" className="shrink-0" onClick={onCopy}>
                {t("tasks.copyDiagnostics")}
              </Button>
            </div>
            <div className="mt-1.5 flex min-w-0 items-start gap-2.5">
              <Avatar room={run.room} />
              <div className="min-w-0 flex-1">
                <h2 className="truncate text-heading font-semibold text-ink" title={hostLabel}>
                  {hostLabel}
                </h2>
                {run.room?.title && run.room.title !== run.room.hostName ? (
                  <p
                    className="mt-0.5 line-clamp-2 wrap-anywhere text-caption text-muted"
                    title={run.room.title}
                  >
                    {run.room.title}
                  </p>
                ) : null}
                <p className="mt-0.5 truncate text-caption text-muted" title={platformLine}>
                  {platformLine}
                </p>
              </div>
            </div>
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label={t("tasks.close") + " · " + t("tasks.detailOpen")}
            title={t("tasks.close")}
            className="focus-ring flex h-7 w-7 shrink-0 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink"
          >
            <X size={16} strokeWidth={1.75} aria-hidden="true" />
          </button>
        </div>

        {hasStatusStrip ? (
          <div className="flex shrink-0 flex-wrap items-center gap-x-2 gap-y-1 border-b border-line px-5 py-2">
            {status.detail ? (
              <span
                className="line-clamp-2 min-w-0 max-w-full flex-1 basis-[200px] wrap-anywhere text-caption text-muted"
                title={sanitizeDisplayText(status.detail)}
              >
                {sanitizeDisplayText(status.detail)}
              </span>
            ) : null}
            {qualityStateNotice ? (
              <span
                role="status"
                className={cx(
                  "tasks-detail-status-note min-w-0 basis-full text-caption leading-4",
                  qualityStateWarn ? "text-warn" : "text-muted",
                )}
                title={qualityStateNotice}
              >
                {qualityStateNotice}
              </span>
            ) : null}
            {recordingSnapshotMissing ? (
              <span className="min-w-0 basis-full wrap-anywhere text-caption text-warn">
                {t("taskDetail.recordingSnapshotMissing")}
              </span>
            ) : null}
            {autoPost ? (
              <span className="text-caption text-muted">
                {[postClip, stageLabel(t, autoPost.stage)].filter(Boolean).join(" · ")}
              </span>
            ) : run.state === "running" && run.stage !== run.state ? (
              <span className="shrink-0 text-caption text-muted">{stageLabel(t, run.stage)}</span>
            ) : null}
            {recording?.deadlineMs != null ? (
              <WaitingRemaining deadlineMs={recording.deadlineMs} layout="inline" />
            ) : null}
          </div>
        ) : null}

        <div
          role="tablist"
          aria-label={t("taskDetail.tabsLabel")}
          className="tasks-detail-tabs"
        >
          {TASK_DETAIL_TABS.map((key) => {
            const active = tab === key;
            const tabLabel = detailTabLabel(t, key);
            return (
              <button
                key={key}
                id={`${tabsId}-tab-${key}`}
                type="button"
                role="tab"
                aria-selected={active}
                aria-controls={`${tabsId}-panel`}
                tabIndex={active ? 0 : -1}
                title={tabLabel}
                onClick={() => setTab(key)}
                onKeyDown={(event) => handleTabKeyDown(event, key)}
                className={cx(
                  "focus-ring -mb-px inline-flex shrink-0 items-center gap-1.5 border-b-2 px-2.5 py-2.5 text-caption transition-colors",
                  active
                    ? "border-accent font-semibold text-ink"
                    : "border-transparent text-muted hover:text-ink",
                )}
              >
                {tabLabel}
                {key === "segments" && !pendingClips ? (
                  <span className="tnum text-meta text-faint">{detailClips.length}</span>
                ) : null}
              </button>
            );
          })}
        </div>

        <div
          ref={timelineScrollRef}
          id={`${tabsId}-panel`}
          role="tabpanel"
          aria-labelledby={`${tabsId}-tab-${tab}`}
          className="min-h-0 flex-1 overflow-auto overflow-x-hidden overscroll-contain px-5 py-4"
        >
          {tab === "overview" ? (
            <>
              {hasNotices ? (
                <div className="flex flex-col gap-2">
                  {repair?.message ? (
                    <div className="rounded-panel border border-line bg-surface px-3 py-2 text-caption text-ink">
                      <TaskMessage message={repair.message} className="wrap-anywhere" />
                    </div>
                  ) : null}
                  {restore ? (
                    <div
                      role="status"
                      className={cx(
                        "rounded-panel border px-3 py-2 text-caption leading-4",
                        restore.tone === "success"
                          ? "border-live/25 bg-live/10 text-live"
                          : restore.tone === "warn"
                            ? "border-warn/30 bg-warn/10 text-warn"
                            : "border-line bg-raised/40 text-ink-soft",
                      )}
                    >
                      <div className="wrap-anywhere">{restore.detail}</div>
                      {restore.meta.length > 0 ? (
                        <div className="mt-0.5 wrap-anywhere text-meta text-muted">{restore.meta.join(" · ")}</div>
                      ) : null}
                    </div>
                  ) : null}
                  {reportId && report ? <TaskReportNotice report={report} /> : null}
                </div>
              ) : null}

              <div className="mt-3 grid grid-cols-[1fr_1fr_1.6fr] gap-2 rounded-panel border border-line bg-canvas/40 px-3 py-2.5">
                <div className="min-w-0">
                  <div className="wrap-anywhere text-meta text-faint">{t(recording ? "monitor.timeRecorded" : "tasks.detailDuration")}</div>
                  <div className={cx("mt-0.5 wrap-anywhere text-body font-medium tabular-nums", recording ? STATUS_TEXT[status.tone] : "text-ink")}>
                    {recording ? clockMs(durationMs) : formatDuration(durationMs)}
                  </div>
                </div>
                <div className="min-w-0">
                  <div className="wrap-anywhere text-meta text-faint">{t("tasks.detailBytes")}</div>
                  <div className="mt-0.5 wrap-anywhere text-body font-medium tabular-nums text-ink">{formatBytes(run.bytes)}</div>
                </div>
                <div className="min-w-0">
                  <div className="wrap-anywhere text-meta text-faint">{t(primaryTime.labelKey)}</div>
                  <div className="mt-0.5 wrap-anywhere text-caption tabular-nums text-ink">
                    {formatTime(primaryTime.value)}
                  </div>
                </div>
              </div>

              {run.state === "queued" ? (
                <div className="mt-2 flex flex-wrap items-center gap-x-3 gap-y-0.5 rounded-panel border border-line bg-canvas/40 px-3 py-2 text-caption text-muted">
                  <span className="min-w-0 wrap-anywhere font-medium text-ink-soft">
                    {t("tasks.waitingKind", { kind: queuedKind })}
                  </span>
                  {queuedReason ? (
                    <span className="min-w-0 basis-full wrap-anywhere">{queuedReason}</span>
                  ) : null}
                  <span className="min-w-0 wrap-anywhere">
                    {queuedRunAt != null
                      ? t("tasks.queuedAt", { time: formatClock(queuedRunAt) })
                      : t("taskDetail.queuedTimeUnknown")}
                  </span>
                  <span className="min-w-0 wrap-anywhere">
                    {queuedRunProgress != null
                      ? `${queuedRunProgress}%`
                      : t("taskDetail.progressUnknown")}
                  </span>
                </div>
              ) : null}

              {hasSpecCard ? (
                <div className="mt-2 overflow-hidden rounded-panel border border-line bg-canvas/40">
                  <DetailField
                    first
                    label={isMergeOutput ? t("tasks.detailOutputSpec") : t("tasks.detailSpec")}
                    value={<TaskSpec spec={runSpec} />}
                  />
                  {showRecordingFields ? (
                    <>
                      <DetailField
                        label={t("tasks.detailTargetQuality")}
                        muted={!recording?.targetQuality?.trim()}
                        value={targetQualityLabel}
                      />
                      <DetailField
                        label={t("taskDetail.lineLabel")}
                        muted={!recording?.line?.trim()}
                        value={actualLineLabel}
                      />
                      <DetailField
                        label={t("taskDetail.codecLabel")}
                        muted={!recording?.codec?.trim()}
                        value={actualCodecLabel}
                      />
                      <DetailField
                        label={t("taskDetail.sourceFormatLabel")}
                        muted={!recording?.sourceFormat?.trim()}
                        value={actualFormatLabel}
                      />
                    </>
                  ) : null}
                  {showRecordingFieldsNote ? (
                    <p className="border-t border-line px-3 py-2 wrap-anywhere text-caption leading-4 text-faint">
                      {recordingFieldsNote}
                    </p>
                  ) : null}
                </div>
              ) : (
                <div className="mt-2 rounded-panel border border-line bg-canvas/40 px-3 py-2.5 text-caption text-faint">
                  {t("taskDetail.noSpec")}
                </div>
              )}

              {singleOverviewFailure ? (() => {
                const taskAction = singleOverviewRetryable
                  ? singleOverviewFailure.kind === "burn"
                    ? "retry_burn"
                    : singleOverviewFailure.kind === "finalize"
                      ? "retry_finalize"
                      : "retry_post"
                  : "open_task";
                const failureDisplay = formatTaskFailureDisplay(
                  singleOverviewFailure.message
                    ? localizedTaskText(t, language, singleOverviewFailure.message) ?? singleOverviewFailure.message
                    : null,
                  {
                    action: taskAction,
                    retryAllowed: singleOverviewRetryable,
                    taskKind: singleOverviewFailure.kind,
                    postMode: singleOverviewFailure.detail,
                    hasRun: false,
                    surface: "drawer",
                  },
                  taskMessageTranslator(t),
                  language,
                );
                const clip = clipText(t, singleOverviewFailure);
                return (
                  <section className="mt-4">
                    <h3 className="text-body font-semibold text-ink">
                      {t("taskDetail.failureSummaryHeading")}
                    </h3>
                    <div className="mt-2 rounded-panel border border-line px-3 py-2.5 text-caption leading-5">
                      <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5">
                        <span className="font-medium text-rec">{taskKindLabel(t, singleOverviewFailure)}</span>
                        {clip ? <span className="text-meta tabular-nums text-faint">{clip}</span> : null}
                      </div>
                      <p className="mt-1 wrap-anywhere text-ink-soft">{failureDisplay.summary}</p>
                      {failureDisplay.actionHint ? (
                        <p className="mt-0.5 wrap-anywhere text-meta text-muted">{failureDisplay.actionHint}</p>
                      ) : null}
                      {failureDisplay.diagnostic && failureDisplay.diagnostic !== failureDisplay.summary ? (
                        <p
                          className="mt-0.5 line-clamp-2 wrap-anywhere font-mono text-meta text-faint"
                          title={failureDisplay.diagnostic}
                        >
                          {t("taskDetail.rawDiagnostic", { text: failureDisplay.diagnostic })}
                        </p>
                      ) : null}
                    </div>
                  </section>
                );
              })() : null}

              {showRetrySection && (retryableTasks.length > 0 || nonRetryableFailedTasks.length > 0) ? (
                <section className="mt-4">
                  <h3 className="text-body font-semibold text-ink">
                    {retryableTasks.length > 0 && nonRetryableFailedTasks.length === 0
                      ? t("tasks.detailRetryHeading")
                      : t("taskDetail.failureSummaryHeading")}
                  </h3>
                  <div className="mt-2 space-y-2">
                    {retryableTasks.map((task) => {
                      const kindLabel = taskKindLabel(t, task);
                      const clip = clipText(t, task);
                      const actionLabel = t(retryActionLabelKey(task));
                      const actionTitle = [actionLabel, kindLabel, clip]
                        .filter(Boolean)
                        .join(" · ");
                      const failureDisplay = formatTaskFailureDisplay(
                        task.message
                          ? localizedTaskText(t, language, task.message) ?? task.message
                          : null,
                        {
                          action:
                            task.kind === "burn"
                              ? "retry_burn"
                              : task.kind === "finalize"
                                ? "retry_finalize"
                                : "retry_post",
                          retryAllowed: true,
                          taskKind: task.kind,
                          postMode: task.detail,
                          hasRun: false,
                          surface: "drawer",
                        },
                        taskMessageTranslator(t),
                        language,
                      );
                      return (
                        <div
                          key={task.id}
                          className="rounded-panel border border-line px-3 py-2.5"
                        >
                          <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
                            <span className="min-w-0 text-caption font-medium text-ink">
                              {kindLabel}
                            </span>
                            {clip ? (
                              <span className="shrink-0 text-meta tabular-nums text-faint">
                                {clip}
                              </span>
                            ) : null}
                            <Button
                              size="sm"
                              variant="secondary"
                              className="ml-auto"
                              disabled={retryBusyFor(task)}
                              title={actionTitle}
                              aria-label={actionTitle}
                              onClick={drawerActionClick((trigger) => onRetry(task, trigger))}
                            >
                              {actionLabel}
                            </Button>
                          </div>
                          <div className="mt-1 space-y-0.5 text-meta leading-4">
                            <div className="wrap-anywhere text-muted">
                              {failureDisplay.summary}
                            </div>
                            {failureDisplay.actionHint ? (
                              <div className="wrap-anywhere text-faint">
                                {failureDisplay.actionHint}
                              </div>
                            ) : null}
                            {failureDisplay.diagnostic && failureDisplay.diagnostic !== failureDisplay.summary ? (
                              <div
                                className="line-clamp-2 wrap-anywhere font-mono text-faint"
                                title={failureDisplay.diagnostic}
                              >
                                {t("taskDetail.rawDiagnostic", { text: failureDisplay.diagnostic })}
                              </div>
                            ) : null}
                          </div>
                        </div>
                      );
                    })}
                    {nonRetryableFailedTasks.map((task) => {
                      const kindLabel = taskKindLabel(t, task);
                      const clip = clipText(t, task);
                      const failureDisplay = formatTaskFailureDisplay(
                        task.message
                          ? localizedTaskText(t, language, task.message) ?? task.message
                          : null,
                        {
                          action: "open_task",
                          retryAllowed: false,
                          taskKind: task.kind,
                          postMode: task.detail,
                          hasRun: false,
                          surface: "drawer",
                        },
                        taskMessageTranslator(t),
                        language,
                      );
                      return (
                        <div
                          key={task.id}
                          className="rounded-panel border border-line px-3 py-2.5"
                        >
                          <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5">
                            <span className="min-w-0 text-caption font-medium text-rec">
                              {kindLabel}
                            </span>
                            {clip ? (
                              <span className="shrink-0 text-meta tabular-nums text-faint">
                                {clip}
                              </span>
                            ) : null}
                          </div>
                          <div className="mt-1 space-y-0.5 text-meta leading-4">
                            <div className="wrap-anywhere text-muted">
                              {failureDisplay.summary}
                            </div>
                            {failureDisplay.actionHint ? (
                              <div className="wrap-anywhere text-faint">
                                {failureDisplay.actionHint}
                              </div>
                            ) : null}
                            {failureDisplay.diagnostic && failureDisplay.diagnostic !== failureDisplay.summary ? (
                              <div
                                className="line-clamp-2 wrap-anywhere font-mono text-faint"
                                title={failureDisplay.diagnostic}
                              >
                                {t("taskDetail.rawDiagnostic", { text: failureDisplay.diagnostic })}
                              </div>
                            ) : null}
                          </div>
                        </div>
                      );
                    })}
                  </div>
                </section>
              ) : null}

              <section className="mt-4">
                <h3 className="text-body font-semibold text-ink">{t("taskDetail.fileHeading")}</h3>
                <div className="mt-2 rounded-panel border border-line bg-canvas/40 px-3 py-2.5">
                  {detailFile ? (
                    <>
                      <div className="text-meta text-faint">
                        {detailFile.source === "recording"
                          ? t("taskDetail.currentFile")
                          : detailFile.representative
                            ? t("taskDetail.representativeFile")
                            : t("taskDetail.committedFile")}
                      </div>
                      <div className="mt-1 select-text break-all font-mono text-caption leading-4 text-ink-soft" title={detailFile.path}>
                        {detailFile.path}
                      </div>
                      {detailFile.representative ? (
                        <p className="mt-1 wrap-anywhere text-meta leading-4 text-faint">
                          {t("taskDetail.representativeFileHint")}
                        </p>
                      ) : null}
                    </>
                  ) : (
                    <p className="wrap-anywhere text-caption leading-4 text-faint">
                      {recording ? t("taskDetail.filePathPending") : t("taskDetail.filePathUnavailable")}
                    </p>
                  )}
                </div>
              </section>

              <section className="mt-4">
                <h3 className="text-body font-semibold text-ink">{t("taskDetail.overviewStages")}</h3>
                <div className="mt-2 rounded-panel border border-line bg-canvas/40 px-3 py-2.5">
                  <StageRail run={run} status={status} />
                  {overallProgress != null ? (
                    <div className="mt-2 flex items-center gap-2">
                      <div
                        className="h-1 min-w-0 flex-1 overflow-hidden rounded-full bg-raised"
                        role="progressbar"
                        aria-valuemin={0}
                        aria-valuemax={100}
                        aria-valuenow={overallProgress}
                      >
                        <div
                          className="h-full rounded-full bg-accent transition-[width] duration-500"
                          style={{ width: overallProgress + "%" }}
                        />
                      </div>
                      <span className="shrink-0 text-meta tabular-nums text-faint">{overallProgress}%</span>
                    </div>
                  ) : run.state === "running" || run.state === "queued" ? (
                    <div className="mt-2 text-meta text-faint">{t("taskDetail.progressUnknown")}</div>
                  ) : null}
                </div>
              </section>

              <section className="mt-4">
                <h3 className="text-body font-semibold text-ink">{t("tasks.detailContext")}</h3>
                <dl className="mt-2 space-y-2 text-caption">
                  <div className="flex gap-3">
                    <dt className="w-[64px] shrink-0 wrap-anywhere text-faint">{runRef.label}</dt>
                    <dd className="min-w-0 flex-1 wrap-anywhere text-muted">{runRef.value}</dd>
                  </div>
                  {contextStart ? (
                    <div className="flex gap-3">
                      <dt className="w-[64px] shrink-0 wrap-anywhere text-faint">{t(contextStart.labelKey)}</dt>
                      <dd className="min-w-0 flex-1 wrap-anywhere text-muted">
                        {formatTime(contextStart.value)}
                      </dd>
                    </div>
                  ) : null}
                  <div className="flex gap-3">
                    <dt className="w-[64px] shrink-0 wrap-anywhere text-faint">{t("tasks.detailRoom")}</dt>
                    <dd className="min-w-0 flex-1 wrap-anywhere text-muted">{run.room?.id ?? "—"}</dd>
                  </div>
                </dl>
              </section>
            </>
          ) : null}

          {tab === "timeline" ? (
            <section aria-label={t("tasks.detailTimeline")}>
              {timelineRows.length > 0 ? (
                <>
                  <div className="tasks-timeline-row border-b border-line pb-2 text-caption font-medium text-muted">
                    <h3>{t("taskDetail.stagesHeading")}</h3>
                    <span>{t("tasks.colState")}</span>
                    <span className="text-right">{t("taskDetail.stageTimes")}</span>
                  </div>
                  <ol>
                    {timelineRows.map((row) => {
                      const { stage } = row;
                      const activeRecord = stage.key === "record" && stage.state === "active";
                      const currentPost = autoPost && stage.key === "post" && stage.state === "active";
                      const stagePercent = currentPost ? autoPost.percent
                        : row.current ? knownProgressPercent(row.current.percent) : knownProgressPercent(stage.percent);
                      const range = row.queued
                        ? stageTimeRange({ start: validQueuedAt(row.queued.queuedAt), end: null, active: true }, run.startedAt, t)
                        : stageTimeRange(row, run.startedAt, t);
                      const steps = row.steps.map((key) => t(key)).join(" · ");
                      const file = stage.key === "commit" || stage.key === "burn"
                        ? detailFilePathValue(stage.detail) : null;
                      const showDetail = stage.detail && stage.detail !== row.issue &&
                        (!file || stage.state === "done" || stage.state === "partial");
                      return (
                        <li key={stage.key} className="border-b border-line py-3">
                          <div className="tasks-timeline-row">
                            <span className="min-w-0 wrap-anywhere text-body font-medium text-ink">
                              {stageLabel(t, stage.key)}
                            </span>
                            {activeRecord ? (
                              <span className={cx("min-w-0 wrap-anywhere text-caption", STATUS_TEXT[status.tone])} title={status.detail}>
                                {status.label}
                              </span>
                            ) : (
                              <span className={cx("min-w-0 wrap-anywhere text-caption", eventStateTone(row.queued?.state ?? stage.state))}>
                                {stateLabel(t, row.queued?.state ?? stage.state)}
                                {row.active && stagePercent != null ? <span className="tnum ml-1">{stagePercent}%</span> : null}
                              </span>
                            )}
                            <span className="tnum min-w-0 text-right text-caption leading-4 text-muted">
                              {range}
                            </span>
                          </div>
                          {row.active && stagePercent != null ? (
                            <div
                              role="progressbar"
                              aria-label={stageLabel(t, stage.key)}
                              aria-valuenow={stagePercent}
                              className="mt-2 h-1 overflow-hidden rounded-full bg-raised"
                            >
                              <div
                                className="h-full rounded-full bg-accent transition-[width] duration-500"
                                style={{ width: stagePercent + "%" }}
                              />
                            </div>
                          ) : null}
                          {showDetail || steps || row.hadFailure || (currentPost && postClip) ? (
                            <div className="mt-1 flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5 text-meta leading-4 text-muted">
                              {showDetail && file ? (
                                <span className="min-w-0 truncate" title={file}>{file.split(/[\\/]/).at(-1)}</span>
                              ) : showDetail ? (
                                <TaskMessage
                                  message={stage.detail}
                                  detailContext={{ kind: stage.key, stage: stage.key, state: stage.state, detail: stage.detail }}
                                  className="min-w-0 whitespace-pre-line break-words wrap-anywhere"
                                />
                              ) : null}
                              {currentPost && postClip ? <span>{postClip}</span> : null}
                              {steps ? <span className="min-w-0 wrap-anywhere text-faint">{steps}</span> : null}
                              {row.hadFailure ? <span className="text-warn">{t("taskDetail.pastFailure")}</span> : null}
                            </div>
                          ) : null}
                          {row.ambiguousIssue ? (
                            <p className="mt-1 wrap-anywhere text-caption text-warn">
                              {t("taskDetail.multipleIssues", { n: row.failureCount })}
                            </p>
                          ) : null}
                          {row.issue !== null ? (() => {
                            const issueRetryable = row.issueTask != null && retryableTaskAllowed(run, row.issueTask);
                            // 单项由底栏处理。多项只操作此处展示的失败任务，不回退到列表默认项。
                            const inlineRetry = showRetrySection && issueRetryable ? row.issueTask : null;
                            const issueAction = issueRetryable && row.issueTask
                              ? row.issueTask.kind === "burn"
                                ? "retry_burn"
                                : row.issueTask.kind === "finalize"
                                  ? "retry_finalize"
                                  : "retry_post"
                              : "open_task";
                            const issueDisplay = formatTaskFailureDisplay(
                              row.issue
                                ? localizedTaskText(t, language, row.issue) ?? row.issue
                                : null,
                              {
                                action: issueAction,
                                retryAllowed: issueRetryable,
                                taskKind: row.issueTask?.kind ?? stage.key,
                                postMode: row.issueTask?.detail,
                                hasRun: false,
                                surface: "drawer",
                              },
                              taskMessageTranslator(t),
                              language,
                            );
                            return (
                              <div className="mt-1 text-caption leading-4 text-rec">
                                {row.failureCount > 1 ? (
                                  <span className="mr-1.5">{t("taskDetail.latestIssue", { n: row.failureCount })}</span>
                                ) : null}
                                {row.issueTask?.clipIndex ? <span className="mr-1.5">{clipOrdinal(t, row.issueTask)}</span> : null}
                                <span className="wrap-anywhere">{issueDisplay.summary}</span>
                                {issueDisplay.actionHint ? (
                                  <span className="mt-0.5 block wrap-anywhere text-meta text-muted">
                                    {issueDisplay.actionHint}
                                  </span>
                                ) : null}
                                {issueDisplay.diagnostic && issueDisplay.diagnostic !== issueDisplay.summary ? (
                                  <span
                                    className="mt-0.5 line-clamp-2 block wrap-anywhere font-mono text-meta text-faint"
                                    title={issueDisplay.diagnostic}
                                  >
                                    {t("taskDetail.rawDiagnostic", { text: issueDisplay.diagnostic })}
                                  </span>
                                ) : null}
                                {inlineRetry ? (
                                  <div className="mt-2">
                                    <Button
                                      size="sm"
                                      variant="secondary"
                                      disabled={retryBusyFor(inlineRetry)}
                                      onClick={drawerActionClick((trigger) => onRetry(inlineRetry, trigger))}
                                    >
                                      {retryFooterLabel(inlineRetry)}
                                    </Button>
                                  </div>
                                ) : null}
                              </div>
                            );
                          })() : null}
                        </li>
                      );
                    })}
                  </ol>
                </>
              ) : null}
              <div className="mt-2">
                {sourceEvents.length > 0 ? (
                  <button
                    type="button"
                    className="focus-ring sticky -top-4 z-10 flex w-full items-center gap-1.5 bg-surface py-2 text-caption text-muted transition-colors hover:text-ink"
                    aria-expanded={showEvents}
                    aria-controls={`${tabsId}-events`}
                    onClick={() => {
                      // 在摘要命中与完整日志间切换时保留检索位置；普通轮询不重新定位。
                      if (initialEventId != null) locatedEventRef.current = null;
                      setShowEvents((open) => !open);
                    }}
                  >
                    <ChevronDown aria-hidden="true" size={14} className={cx("shrink-0", !showEvents && "-rotate-90")} />
                    <span className="shrink-0 font-medium">
                      {usingResultEvents ? t("taskDetail.taskResults") : t("taskDetail.rawEvents")}
                    </span>
                    {showEvents || !ACTIVE_RUN_STATES.has(run.state) ? (
                      <span className="ml-auto min-w-0 max-w-full wrap-anywhere text-right text-meta tabular-nums text-faint">
                        {usingResultEvents
                          ? t("taskDetail.resultSummarySource")
                          : t("tasks.timelineLoaded", { n: events.length })}
                      </span>
                    ) : null}
                  </button>
                ) : null}
                <div id={`${tabsId}-events`}>
                  {missingEventHint ? (
                    <div
                      role="status"
                      className="mb-2 text-caption leading-4 text-warn"
                    >
                      {missingEventHint === "loadEarlier"
                        ? t("taskDetail.eventLoadEarlierHint")
                        : t("taskDetail.eventNotFoundHint")}
                    </div>
                  ) : null}
                  {!usingResultEvents && (showEvents || missingEventHint || eventsOlderPinned) && (eventsHasMore || eventsOlderPinned) ? (
                    <div className="mb-2 flex flex-wrap items-center gap-x-2 gap-y-1">
                      {eventsHasMore ? (
                        <Button
                          size="sm"
                          variant="ghost"
                          disabled={eventsLoadingMore || eventsLoadingLatest}
                          onClick={() => void loadOlder()}
                        >
                          {eventsLoadingMore ? t("tasks.timelineLoadingEarlier") : t("tasks.timelineLoadEarlier")}
                        </Button>
                      ) : null}
                      {eventsOlderPinned && onLoadLatest ? (
                        <Button
                          size="sm"
                          variant="secondary"
                          loading={eventsLoadingLatest}
                          loadingLabel={t("tasks.timelineLoadingLatest")}
                          disabled={eventsLoadingMore || eventsLoadingLatest}
                          onClick={() => void onLoadLatest()}
                        >
                          {t("tasks.timelineBackToLatest")}
                        </Button>
                      ) : null}
                    </div>
                  ) : null}
                  {!usingResultEvents && eventsOlderPinned && events.length > 0 ? (
                    <div
                      role="status"
                      className="mb-2 flex flex-wrap items-center gap-x-2 gap-y-1 text-meta leading-4 text-muted"
                    >
                      <span className="min-w-0 wrap-anywhere">{t("tasks.timelinePinnedHint")}</span>
                      {eventsLatestError ? (
                        <span role="alert" className="min-w-0 wrap-anywhere text-warn">
                          {t("tasks.timelineLatestFailed")}
                        </span>
                      ) : null}
                    </div>
                  ) : null}
                  {eventsError && events.length > 0 ? (
                    <div className="mb-2 text-caption text-muted">{t("taskDetail.timelinePartialError")}</div>
                  ) : null}
                  {events.length === 0 && eventsLoading ? (
                    <div className="px-1 py-2 text-caption text-faint">{t("tasks.timelineLoading")}</div>
                  ) : events.length === 0 && eventsError ? (
                    <div className="px-1 py-2 text-caption text-muted">{t("tasks.timelineError")}</div>
                  ) : sourceEvents.length === 0 ? (
                    <div className="px-1 py-2 text-caption text-faint">{t("tasks.timelineEmpty")}</div>
                  ) : visibleTimeline.length > 0 ? (
                    <ol className="border-t border-line">
                      {visibleTimeline.map((event) => {
                        const highlighted = !usingResultEvents && initialEventId != null && event.id === initialEventId;
                        const eventPercent = knownProgressPercent(event.percent);
                        return (
                          <li
                            key={`${usingResultEvents ? "summary" : "event"}-${event.id}`}
                            data-event-id={usingResultEvents ? undefined : event.id}
                            data-result-summary={usingResultEvents ? "true" : undefined}
                            data-event-highlight={highlighted ? "true" : undefined}
                            aria-current={highlighted ? "true" : undefined}
                            className={cx(
                              "border-b border-line px-3 py-2.5 last:border-b-0",
                              highlighted && "bg-accent-soft",
                            )}
                          >
                            {highlighted ? <span className="sr-only">{t("taskDetail.eventHit")}</span> : null}
                            <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5">
                              <span className={cx("tnum shrink-0 text-meta", highlighted ? "text-accent-text" : "text-faint")}>
                                {formatClock(event.at)}
                              </span>
                              {(() => {
                                const eventStageText = stageLabel(t, event.stage);
                                const eventStateText = stateLabel(t, event.state);
                                return (
                                  <>
                                    <span className={cx("min-w-0 wrap-anywhere text-caption font-medium", highlighted ? "text-accent-text" : "text-ink")}>
                                      {eventStageText}
                                    </span>
                                    {eventStateText && eventStateText !== eventStageText ? (
                                      <span className={cx("min-w-0 wrap-anywhere text-meta", highlighted ? "font-medium text-accent-text" : eventStateTone(event.state))}>
                                        {eventStateText}
                                      </span>
                                    ) : null}
                                  </>
                                );
                              })()}
                              {eventPercent != null && eventPercent < 100 ? (
                                <span className={cx("text-meta tabular-nums", highlighted ? "text-accent-text" : "text-faint")}>
                                  {eventPercent}%
                                </span>
                              ) : null}
                            </div>
                            {event.state === "failed" || event.state === "interrupted" ? (() => {
                              const eventFailure = formatTaskFailureDisplay(
                                event.message
                                  ? localizedTaskText(t, language, event.message) ?? event.message
                                  : null,
                                { taskKind: event.kind, retryAllowed: false, surface: "event" },
                                taskMessageTranslator(t),
                                language,
                              );
                              return (
                                <span
                                  className={cx(
                                    "mt-0.5 block whitespace-pre-line break-words wrap-anywhere text-meta leading-4",
                                    highlighted ? "text-accent-text" : "text-muted",
                                  )}
                                >
                                  <span className="block">{eventFailure.summary}</span>
                                  {eventFailure.diagnostic && eventFailure.diagnostic !== eventFailure.summary ? (
                                    <span
                                      className="mt-0.5 line-clamp-2 block font-mono text-faint"
                                      title={eventFailure.diagnostic}
                                    >
                                      {t("taskDetail.rawDiagnostic", { text: eventFailure.diagnostic })}
                                    </span>
                                  ) : null}
                                </span>
                              );
                            })() : event.message ? (
                              <TaskMessage
                                message={event.message}
                                detailContext={
                                  usingResultEvents && !resultTaskById.get(event.taskId)?.message
                                    ? resultTaskById.get(event.taskId)
                                    : null
                                }
                                className={cx(
                                  "mt-0.5 block whitespace-pre-line break-words wrap-anywhere text-meta leading-4",
                                  highlighted ? "text-accent-text" : "text-muted",
                                )}
                              />
                            ) : null}
                          </li>
                        );
                      })}
                    </ol>
                  ) : null}
                </div>
              </div>
            </section>
          ) : null}

          {tab === "segments" ? (
            detailClips.length > 0 ? (
              <section>
                <div className="flex items-baseline gap-2">
                  <h3 className="text-body font-semibold text-ink">{t("tasks.detailClips")}</h3>
                  {!pendingClips ? (
                    <span className="text-meta tabular-nums text-faint">{detailClips.length}</span>
                  ) : null}
                </div>
                {run.specsMixed ? (
                  <p className="mt-1 text-caption text-warn">{t("taskDetail.mixedSpecs")}</p>
                ) : null}
                <div className="mt-2 space-y-2">
                  {detailClips.map((clip) => {
                    const clipLabel =
                      !pendingClips && clipDenominator > 1
                        ? t("tasks.clipOf", { index: clip.clipIndex, count: clipDenominator })
                        : t("tasks.detailClipItem", { index: clip.clipIndex });
                    const clipSpec = resolveClipMediaSpec(clip, recording);
                    const clipDisplay = resolveClipDisplayState(run, clip, recording);
                    return (
                      <div key={clip.sessionId} className="rounded-panel border border-line px-3 py-2.5">
                        <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
                          <span className="shrink-0 text-caption font-medium tabular-nums text-ink">
                            {clipLabel}
                          </span>
                          {clipDisplay.state ? (
                            <StatusLabel status={clipDisplay.active ? status : taskStatus(t, clipDisplay.state)} />
                          ) : null}
                          <span className="ml-auto min-w-0 text-right">
                            <TaskSpec spec={clipSpec} />
                          </span>
                        </div>
                      </div>
                    );
                  })}
                </div>
              </section>
            ) : (
              <InlineEmpty
                icon="tasks"
                title={t("taskDetail.segmentsEmptyTitle")}
                description={t("taskDetail.segmentsEmptyHint")}
                className="rounded-panel border border-dashed border-line-strong"
              />
            )
          ) : null}

          {tab === "diagnostics" ? (
            <>
              <section>
                <div className="flex items-baseline gap-2">
                  <h3 className="text-body font-semibold text-ink">{t("taskDetail.diagnosticsHeading")}</h3>
                  <span className="text-meta text-faint">{t("taskDetail.diagnosticsReadOnly")}</span>
                </div>
                <pre className="mt-2 select-text whitespace-pre-wrap break-words wrap-anywhere rounded-panel border border-line bg-canvas/40 px-3 py-2.5 font-mono text-caption leading-5 text-ink-soft">
                  {diagnosticsText}
                </pre>
                <div className="mt-2 flex flex-wrap items-center gap-2">
                  <p className="min-w-0 flex-1 wrap-anywhere text-meta leading-4 text-faint">
                    {t("taskDetail.diagnosticsPrivacy")}
                  </p>
                  <Button size="sm" variant="secondary" onClick={onCopy}>
                    {t("tasks.copyDiagnostics")}
                  </Button>
                </div>
              </section>

              <section className="mt-4">
                <h3 className="text-body font-semibold text-ink">{t("tasks.detailTasks")}</h3>
                <div className="mt-2 overflow-hidden rounded-panel border border-line">
                  {run.tasks.length === 0 ? (
                    <div className="px-3 py-3 text-caption text-faint">{t("tasks.detailNoTasks")}</div>
                  ) : (
                    run.tasks.map((task) => {
                      const queuedAt = validQueuedAt(task.queuedAt);
                      const progress = knownProgressPercent(task.percent);
                      const active = task.state === "running" || task.state === "queued";
                      const kindLabel = taskKindLabel(t, task);
                      const clip = pendingClips ? clipOrdinal(t, task) : clipText(t, task);
                      const taskRetryable = retryableTaskAllowed(run, task);
                      const actionLabel = taskRetryable ? t(retryActionLabelKey(task)) : "";
                      const actionTitle = [actionLabel, kindLabel, clip]
                        .filter(Boolean)
                        .join(" · ");
                      const duplicateCustomDetail =
                        (task.kind === "post" || task.kind === "remux") &&
                        (task.detail === "custom" || task.detail === "convert" || task.detail === "source") &&
                        !task.message;
                      const isBrokenTask = task.state === "failed" || task.state === "interrupted";
                      return (
                        <div key={task.id} className="border-b border-line px-3 py-2.5 last:border-b-0">
                          <div className="flex items-center gap-2">
                            <span className="shrink-0 text-meta text-muted">
                              {kindLabel}
                            </span>
                            <span className="min-w-0 flex-1 truncate text-caption text-ink" title={task.title}>
                              {task.title}
                            </span>
                            <StatusLabel status={task.kind === "record" && task.state === "running" ? status : taskStatus(t, task.state)} />
                          </div>
                          <div className="mt-1 flex items-start gap-2 text-meta text-faint">
                            {clip ? <span className="shrink-0 tabular-nums">{clip}</span> : null}
                            {queuedAt != null || task.state === "queued" ? (
                              <span className="shrink-0 tabular-nums">
                                {queuedAt != null
                                  ? t("tasks.queuedAt", { time: formatClock(queuedAt) })
                                  : t("taskDetail.queuedTimeUnknown")}
                              </span>
                            ) : null}
                            <span className="min-w-0 flex-1 whitespace-pre-line break-words wrap-anywhere text-muted">
                              {isBrokenTask ? (() => {
                                const taskAction = taskRetryable
                                  ? task.kind === "burn"
                                    ? "retry_burn"
                                    : task.kind === "finalize"
                                      ? "retry_finalize"
                                      : "retry_post"
                                  : "open_task";
                                const taskFailure = formatTaskFailureDisplay(
                                  task.message
                                    ? localizedTaskText(t, language, task.message) ?? task.message
                                    : null,
                                  {
                                    action: taskAction,
                                    retryAllowed: taskRetryable,
                                    taskKind: task.kind,
                                    postMode: task.detail,
                                    hasRun: false,
                                    surface: "drawer",
                                  },
                                  taskMessageTranslator(t),
                                  language,
                                );
                                return (
                                  <>
                                    <span className="block wrap-anywhere">{taskFailure.summary}</span>
                                    {taskFailure.actionHint ? (
                                      <span className="mt-0.5 block wrap-anywhere text-faint">
                                        {taskFailure.actionHint}
                                      </span>
                                    ) : null}
                                    {taskFailure.diagnostic && taskFailure.diagnostic !== taskFailure.summary ? (
                                      <span
                                        className="mt-0.5 line-clamp-2 block wrap-anywhere font-mono text-meta text-faint"
                                        title={taskFailure.diagnostic}
                                      >
                                        {t("taskDetail.rawDiagnostic", { text: taskFailure.diagnostic })}
                                      </span>
                                    ) : null}
                                  </>
                                );
                              })() : duplicateCustomDetail ? null : task.message || task.detail ? (
                                <TaskMessage
                                  message={task.message || task.detail}
                                  detailContext={task.message ? null : task}
                                />
                              ) : task.stage !== "starting" ? (
                                stageLabel(t, task.stage)
                              ) : null}
                            </span>
                            {progress != null ? (
                              <span className="shrink-0 tabular-nums">{progress}%</span>
                            ) : active ? (
                              <span className="shrink-0">{t("taskDetail.progressUnknown")}</span>
                            ) : null}
                          </div>
                          {taskRetryable ? (
                            <div className="mt-2 flex justify-end">
                              <Button
                                size="sm"
                                variant="secondary"
                                disabled={retryBusyFor(task)}
                                title={actionTitle}
                                aria-label={actionTitle}
                                onClick={drawerActionClick((trigger) => onRetry(task, trigger))}
                              >
                                {actionLabel}
                              </Button>
                            </div>
                          ) : null}
                        </div>
                      );
                    })
                  )}
                </div>
              </section>
            </>
          ) : null}
        </div>

        <div className="flex shrink-0 flex-wrap items-center gap-2 border-t border-line px-5 py-3">
          {canOpenFiles ? (
            <Button size="sm" variant="secondary" onClick={onOpenFiles}>
              {t("tasks.openFiles")}
            </Button>
          ) : null}
          <div className="ml-auto flex flex-wrap items-center justify-end gap-2">
            {recording ? (
              <Button
                size="sm"
                variant="secondary"
                disabled={stopBusy}
                onClick={drawerActionClick((trigger) => onStopRecording(trigger))}
              >
                {t("tasks.stopRecording")}
              </Button>
            ) : null}
            {!showRetrySection && tab !== "diagnostics" && retryableTasks.length === 1 && retryFinalizeTask ? (
              <Button
                size="sm"
                variant="secondary"
                disabled={retryBusyFor(retryFinalizeTask)}
                onClick={drawerActionClick((trigger) => onRetry(retryFinalizeTask, trigger))}
              >
                {retryFooterLabel(retryFinalizeTask)}
              </Button>
            ) : null}
            {!showRetrySection && tab !== "diagnostics" && retryableTasks.length === 1 && retryTask ? (
              <Button
                size="sm"
                variant="secondary"
                disabled={retryBusyFor(retryTask)}
                onClick={drawerActionClick((trigger) => onRetry(retryTask, trigger))}
              >
                {retryFooterLabel(retryTask)}
              </Button>
            ) : null}
            {cancelTask ? (
              <Button
                size="sm"
                variant="secondary"
                disabled={cancelBusy}
                onClick={drawerActionClick((trigger) => onCancel(cancelTask, trigger))}
              >
                {t("tasks.cancel")}
              </Button>
            ) : null}
            <Button size="sm" variant="primary" onClick={onClose}>
              {t("tasks.close")}
            </Button>
          </div>
        </div>
      </aside>
    </div>,
    document.body,
  );
}
