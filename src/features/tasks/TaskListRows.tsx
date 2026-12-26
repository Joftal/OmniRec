import type { MouseEvent as ReactMouseEvent, ReactNode } from "react";
import type { TFunction } from "i18next";
import { useTranslation } from "react-i18next";
import { FolderOpen, PanelRightOpen, RotateCw, Square, TriangleAlert, X } from "lucide-react";
import type { Incident } from "../../lib/bindings/Incident";
import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";
import type { RoomView } from "../../lib/bindings/RoomView";
import type { RunRoom } from "../../lib/bindings/RunRoom";
import type { RunView } from "../../lib/bindings/RunView";
import type { TaskView } from "../../lib/bindings/TaskView";
import { Button, Chip, cx } from "../../components/ui/Controls";
import { PlatformBadge } from "../../components/ui/PlatformBadge";
import { StatusLabel, STATUS_TEXT, WaitingRemaining } from "../recording/RecordingStatus";
import { recordingTaskId } from "../monitor/liveDuration";
import { roomTimeLabel } from "../monitor/roomMediaSpec";
import { useTaskDurationMs } from "../monitor/useTaskDuration";
import { clockMs, datetime as formatTime } from "../recording/recordingTime";
import { displayRunEnd, resolveRunMediaSpec } from "./mergePresentation";
import type { MediaSpecInput } from "../recording/mediaSpecCore";
import {
  fallbackPlatformLabel,
  incidentDetailParts,
  incidentDisplayHeading,
  incidentRoomMatches,
  incidentRoomMetaText,
  incidentSublineText,
  incidentTypeKey,
  pendingKindOfIncident,
  runResult,
  validQueuedAt,
  type IncidentDetailContext,
} from "./taskListLogic";
import { formatTaskFailureDisplay } from "./taskEventText";
import { clipRegistrationPending, currentAutoPost, retryActionLabelKey, retryableTaskAllowed } from "./taskDetail";
import { recordingQualityState, recordingWaiting, runStatus, stateLabel } from "./runStatus";
import type { TaskListFocusSource } from "./taskFocus.ts";
import { resolveRowActionTrigger } from "./taskRowAction.ts";
import {
  Avatar,
  MergeKindBadge,
  TaskSpec,
  activeTask,
  canCancel,
  clipOrdinal,
  clipText,
  failedFinalizeTask,
  failedTask,
  formatBytes,
  formatClock,
  formatDuration,
  formatElapsed,
  localizedTaskText,
  platformName,
  progressOf,
  queuedTask,
  queuedTasks,
  stageLabel,
  taskDetailLabel,
  taskKindLabel,
  taskRestoreCopy,
} from "./TaskPresentation";

function RowActionButton({
  label,
  onClick,
  disabled,
  danger,
  children,
}: {
  label: string;
  onClick: (trigger: HTMLElement) => void;
  disabled?: boolean;
  danger?: boolean;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      className={cx("tasks-row-action focus-ring", danger && "is-danger")}
      aria-label={label}
      title={label}
      disabled={disabled}
      onClick={(event) => {
        event.stopPropagation();
        const trigger = resolveRowActionTrigger(event);
        if (trigger) onClick(trigger);
      }}
      onKeyDown={(event) => event.stopPropagation()}
    >
      <span aria-hidden="true">{children}</span>
    </button>
  );
}

function rowButtonClick(handler: (trigger: HTMLElement) => void) {
  return (event: ReactMouseEvent<HTMLButtonElement>) => {
    event.stopPropagation();
    const trigger = resolveRowActionTrigger(event);
    if (trigger) handler(trigger);
  };
}

function rowAria(parts: Array<string | null | undefined>): string {
  return parts.filter(Boolean).join(", ");
}

function readablePlatform(t: TFunction, platform: string | null | undefined): string {
  return fallbackPlatformLabel(platform, platformName(t, platform));
}

function hostNameOf(t: TFunction, run: RunView): string {
  return run.room?.hostName || run.room?.title || t("tasks.detailNoRoom");
}

function clipSummary(t: TFunction, run: RunView): string | null {
  if (clipRegistrationPending(run)) return null;
  const count = run.clips.length;
  if (count > 1) return t("tasks.sizeMultiClip", { n: count });
  if (count === 1) return t("tasks.sizeSingleClip");
  if (run.state === "recording") return null;
  if (run.stage === "starting" || run.state === "running") {
    return t("tasks.sizeOutputPending");
  }
  return null;
}

export function ActiveRunRow({
  run,
  view,
  recording,
  selected,
  busy,
  onOpen,
  onStopRecording,
  onCancelTask,
}: {
  run: RunView;
  view?: RoomView;
  recording: RecordingInfo | null;
  selected: boolean;
  busy: (key: string) => boolean;
  onOpen: (trigger: HTMLElement) => void;
  onStopRecording: (trigger: HTMLElement) => void;
  onCancelTask: (task: TaskView, trigger: HTMLElement) => void;
}) {
  const { t, i18n } = useTranslation();
  const language = i18n.resolvedLanguage ?? i18n.language;
  const status = runStatus(t, run, recording);
  const autoPost = currentAutoPost(run);
  const task = autoPost?.task ?? activeTask(run);
  const percent = run.state === "recording" ? null : autoPost ? autoPost.percent : progressOf(run);
  const restore = taskRestoreCopy(t, recording);
  const durationMs = useTaskDurationMs(recording, run.durationMs);
  const roomStart =
    view && (recording || run.stage === "starting")
      ? roomTimeLabel(view.room, recording, undefined)
      : null;
  const recordingStart =
    recording?.startedAt && recording.startedAt > 0 ? recording.startedAt : null;
  // 录制中与详情一致显示开录时间；尚未取得录制快照时才回退到开播时间。
  const start =
    recordingStart != null
      ? { key: "monitor.timeRecordingStart", seconds: recordingStart }
      : roomStart;
  const qualityOnly =
    task?.kind === "record" &&
    !!task.detail &&
    (task.detail === recording?.quality || task.detail === run.quality);
  const coreDetail = restore
    ? [restore.detail, ...restore.meta].join(" · ")
    : localizedTaskText(t, language, task?.message) ||
      (!qualityOnly &&
        (taskDetailLabel(t, language, task) ||
          localizedTaskText(t, language, task?.detail))) ||
      status.detail ||
      null;
  const clip = autoPost
    ? clipOrdinal(t, autoPost.task)
    : task && !clipRegistrationPending(run) ? clipText(t, task) : null;
  const detail = [clip, coreDetail].filter(Boolean).join(" · ") || null;
  const runSpec: MediaSpecInput | null =
    run.stage === "starting" ? {} : resolveRunMediaSpec(run, recording);
  const cancelTask = canCancel(run);
  const roomName = hostNameOf(t, run);
  const waiting = recordingWaiting(recording);
  const qualityState = recordingQualityState(recording);
  const tags: Array<{ label: string; tone: "warn" | "neutral" }> = [];
  if (!waiting && qualityState === "lower") {
    tags.push({ label: t("tasks.tagDowngraded"), tone: "warn" });
  }
  if (run.specsMixed) tags.push({ label: t("tasks.tagMixed"), tone: "warn" });
  const hasKnownSpec =
    Boolean(runSpec?.quality && runSpec.quality.trim()) ||
    runSpec?.videoWidth != null ||
    runSpec?.videoHeight != null;
  // 规格组件自身会显示“待确认”，只有完全没有规格输入时才用标签补充，避免重复标签。
  if (tags.length === 0 && !hasKnownSpec && runSpec == null) {
    tags.push({ label: t("tasks.qualityPending"), tone: "neutral" });
  }
  const isRecordingState = run.state === "recording";
  const isFinalizingState = run.state === "finalizing" && !autoPost;
  const showStatusLabel = isRecordingState || isFinalizingState;
  const stageTitle = isFinalizingState ? status.label : stageLabel(t, autoPost?.stage ?? run.stage);
  const startLabel = start ? t(start.key) : "";
  // starting 阶段缺失真实开播/开录时间时显示 —，不能把每拍刷新的占位 startedAt 当开始时间。
  const startSeconds =
    start?.seconds ??
    recording?.startedAt ??
    (run.stage === "starting" ? null : run.startedAt);
  const startTitle =
    startLabel || recording
      ? `${startLabel || t("monitor.timeRecordingStart")} ${formatTime(startSeconds)}`
      : `${t("tasks.detailStarted")} ${formatTime(startSeconds)}`;
  const durationLabel = t(recording ? "monitor.timeRecorded" : "tasks.detailDuration");
  const sizeSub = clipSummary(t, run);
  const platformLabel = readablePlatform(t, run.room?.platform);
  const roomKeyText = run.room?.roomKey ? t("tasks.roomKeyLabel", { key: run.room.roomKey }) : "—";
  return (
    <div
      role="row"
      tabIndex={0}
      data-run-id={run.id}
      data-task-id={recording ? recordingTaskId(recording) : undefined}
      data-selected={selected ? "true" : undefined}
      aria-label={rowAria([
        roomName,
        run.room?.title,
        showStatusLabel ? status.label : stageTitle,
      ])}
      className="tasks-row tasks-grid-row"
      onClick={(event) => onOpen(event.currentTarget)}
      onKeyDown={(event) => {
        if (event.target !== event.currentTarget) return;
        if (event.key !== "Enter" && event.key !== " ") return;
        event.preventDefault();
        onOpen(event.currentTarget);
      }}
    >
      <div role="cell" className="tasks-cell tasks-cell-host">
        <Avatar room={run.room} />
        <div className="tasks-host-text">
          <div className="tasks-host-line">
            <span className="tasks-host-name" title={roomName}>
              {roomName}
            </span>
            <MergeKindBadge run={run} />
          </div>
          <span className="tasks-host-title" title={run.room?.title}>
            {run.room?.title ?? "—"}
          </span>
        </div>
      </div>
      <div role="cell" className="tasks-cell">
        <span className="tasks-line-main" title={platformLabel}>
          {platformLabel}
        </span>
        <span className="tasks-line-sub tnum" title={roomKeyText}>
          {roomKeyText}
        </span>
      </div>
      <div role="cell" className="tasks-cell tasks-cell-stage">
        <div className="tasks-stage-line">
          {showStatusLabel ? (
            <StatusLabel status={status} />
          ) : (
            <span className={cx("tasks-stage-label", STATUS_TEXT[status.tone])} title={stageTitle}>
              {stageTitle}
            </span>
          )}
          {percent != null ? <span className="tasks-percent tnum">{percent}%</span> : null}
        </div>
        {percent != null ? (
          <div className="tasks-progress" aria-hidden="true">
            <i style={{ width: `${percent}%` }} />
          </div>
        ) : null}
        {detail ? (
          <span
            className={cx(
              "tasks-stage-detail",
              restore?.tone === "warn" && "text-warn",
              restore?.tone === "success" && "text-live",
            )}
            title={detail}
          >
            {detail}
          </span>
        ) : null}
      </div>
      <div role="cell" className="tasks-cell tasks-cell-spec">
        <TaskSpec spec={runSpec} compact />
        {tags.length > 0 ? (
          <span className="flex min-w-0 flex-wrap gap-x-2 gap-y-0.5">
            {tags.map((tag) => (
              <Chip key={tag.label} size="sm" tone={tag.tone} title={tag.label} className="max-w-full wrap-anywhere">
                {tag.label}
              </Chip>
            ))}
          </span>
        ) : null}
      </div>
      <div role="cell" className="tasks-cell tasks-cell-time">
        <span className="tasks-line-main tnum" title={startTitle}>
          {formatClock(startSeconds ?? 0)}
        </span>
        <span
          className="tasks-line-sub tnum"
          title={`${durationLabel} ${recording ? clockMs(durationMs) : formatDuration(durationMs)}`}
        >
          {durationLabel}{" "}
          <span className={recording ? STATUS_TEXT[status.tone] : undefined}>
            {recording ? clockMs(durationMs) : formatDuration(durationMs)}
          </span>
        </span>
        {recording?.deadlineMs != null ? (
          <WaitingRemaining deadlineMs={recording.deadlineMs} layout="row" />
        ) : null}
      </div>
      <div role="cell" className="tasks-cell tasks-cell-size">
        <span className="tasks-line-main tnum" title={run.bytes > 0 ? formatBytes(run.bytes) : "—"}>
          {run.bytes > 0 ? formatBytes(run.bytes) : "—"}
        </span>
        {sizeSub ? (
          <span className="tasks-line-sub" title={sizeSub}>
            {sizeSub}
          </span>
        ) : null}
      </div>
      <div
        role="cell"
        className="tasks-cell tasks-cell-actions"
        onClick={(event) => event.stopPropagation()}
        onKeyDown={(event) => event.stopPropagation()}
      >
        {recording ? (
          <RowActionButton
            label={`${t("tasks.stopRecording")} ${roomName}`}
            danger
            disabled={busy(`stop:${run.id}`)}
            onClick={onStopRecording}
          >
            <Square size={12} strokeWidth={1.8} />
          </RowActionButton>
        ) : null}
        {cancelTask ? (
          <RowActionButton
            label={`${t("tasks.cancel")} ${roomName}`}
            danger
            disabled={busy(`cancel:${cancelTask.id}`)}
            onClick={(trigger) => onCancelTask(cancelTask, trigger)}
          >
            <X size={14} strokeWidth={1.8} />
          </RowActionButton>
        ) : null}
        <RowActionButton
          label={`${t("tasks.detailOpen")} ${roomName}`}
          onClick={onOpen}
        >
          <PanelRightOpen size={14} strokeWidth={1.7} />
        </RowActionButton>
      </div>
    </div>
  );
}

export function QueuedRunRow({
  run,
  now,
  selected,
  busy,
  onOpen,
  onCancelTask,
}: {
  run: RunView;
  now: number;
  selected: boolean;
  busy: (key: string) => boolean;
  onOpen: (trigger: HTMLElement) => void;
  onCancelTask: (task: TaskView, trigger: HTMLElement) => void;
}) {
  const { t, i18n } = useTranslation();
  const language = i18n.resolvedLanguage ?? i18n.language;
  const tasks = queuedTasks(run);
  const autoPost = currentAutoPost(run);
  const task = autoPost?.task ?? queuedTask(run);
  const queuedAt = validQueuedAt(task?.queuedAt);
  const wait = queuedAt == null ? null : Math.max(0, now - queuedAt);
  const kindLabel = task ? taskKindLabel(t, task) : t("tasks.stateQueued");
  const more = tasks.length > 1 ? ` +${tasks.length - 1}` : "";
  const detailLabel = task ? taskDetailLabel(t, language, task) : null;
  const reason = task
    ? localizedTaskText(t, language, task.message) ||
      (detailLabel && detailLabel !== kindLabel ? detailLabel : null) ||
      null
    : null;
  const runSpec = resolveRunMediaSpec(run, null);
  const cancelTask = canCancel(run);
  const roomName = hostNameOf(t, run);
  const clip = autoPost ? clipOrdinal(t, autoPost.task) : task ? clipText(t, task) : null;
  const platformLabel = readablePlatform(t, run.room?.platform);
  const roomKeyText = run.room?.roomKey ? t("tasks.roomKeyLabel", { key: run.room.roomKey }) : "—";
  const queuedKindText = t("tasks.waitingKind", { kind: `${kindLabel}${more}` });
  const queuedDetail = [
    clip,
    autoPost?.percent != null ? `${autoPost.percent}%` : null,
    reason ||
      (wait != null
        ? t("tasks.waitingSlot", { time: formatElapsed(wait) })
        : t("tasks.waitingSlotUnknown")),
  ].filter(Boolean).join(" · ");
  return (
    <div
      role="row"
      tabIndex={0}
      data-run-id={run.id}
      data-selected={selected ? "true" : undefined}
      aria-label={rowAria([roomName, run.room?.title, t("tasks.stateQueued")])}
      className="tasks-row tasks-grid-row"
      onClick={(event) => onOpen(event.currentTarget)}
      onKeyDown={(event) => {
        if (event.target !== event.currentTarget) return;
        if (event.key !== "Enter" && event.key !== " ") return;
        event.preventDefault();
        onOpen(event.currentTarget);
      }}
    >
      <div role="cell" className="tasks-cell tasks-cell-host">
        <Avatar room={run.room} />
        <div className="tasks-host-text">
          <div className="tasks-host-line">
            <span className="tasks-host-name" title={roomName}>
              {roomName}
            </span>
            <MergeKindBadge run={run} />
          </div>
          <span className="tasks-host-title" title={run.room?.title}>
            {run.room?.title ?? "—"}
          </span>
        </div>
      </div>
      <div role="cell" className="tasks-cell">
        <span className="tasks-line-main" title={platformLabel}>
          {platformLabel}
        </span>
        <span className="tasks-line-sub tnum" title={roomKeyText}>
          {roomKeyText}
        </span>
      </div>
      <div role="cell" className="tasks-cell">
        <span className="tasks-line-main text-warn" title={queuedKindText}>
          {queuedKindText}
        </span>
        <span className="tasks-line-sub" title={queuedDetail}>
          {queuedDetail}
        </span>
      </div>
      <div role="cell" className="tasks-cell tasks-cell-spec">
        <TaskSpec spec={runSpec} compact />
      </div>
      <div role="cell" className="tasks-cell tasks-cell-time">
        <span className="tasks-line-main tnum" title={formatDuration(run.durationMs)}>
          {formatDuration(run.durationMs)}
        </span>
        <span className="tasks-line-sub tnum" title={formatBytes(run.bytes)}>
          {formatBytes(run.bytes)}
        </span>
      </div>
      <div role="cell" className="tasks-cell tasks-cell-wait">
        <span
          className="tasks-line-main tnum"
          title={wait != null ? formatElapsed(wait) : "—"}
        >
          {wait != null ? formatElapsed(wait) : "—"}
        </span>
        <span
          className="tasks-line-sub tnum"
          title={queuedAt != null ? formatTime(queuedAt) : undefined}
        >
          {queuedAt != null
            ? t("tasks.queuedAt", { time: formatClock(queuedAt) })
            : t("tasks.queuedAtUnknown")}
        </span>
      </div>
      <div
        role="cell"
        className="tasks-cell tasks-cell-actions"
        onClick={(event) => event.stopPropagation()}
        onKeyDown={(event) => event.stopPropagation()}
      >
        {cancelTask ? (
          <RowActionButton
            label={`${t("tasks.cancel")} ${roomName}`}
            danger
            disabled={busy(`cancel:${cancelTask.id}`)}
            onClick={(trigger) => onCancelTask(cancelTask, trigger)}
          >
            <X size={14} strokeWidth={1.8} />
          </RowActionButton>
        ) : null}
        <RowActionButton
          label={`${t("tasks.detailOpen")} ${roomName}`}
          onClick={onOpen}
        >
          <PanelRightOpen size={14} strokeWidth={1.7} />
        </RowActionButton>
      </div>
    </div>
  );
}

function historyResultCopy(t: TFunction, run: RunView): { label: string; tone: string } {
  switch (runResult(run)) {
    case "done":
      return { label: t("tasks.resultSuccess"), tone: "text-live" };
    case "partial":
      return { label: t("tasks.resultPartial"), tone: "text-warn" };
    case "failed":
      return { label: t("tasks.resultFailed"), tone: "text-rec" };
    case "cancelled":
      return { label: t("tasks.resultCancelled"), tone: "text-muted" };
    case "interrupted":
      return { label: t("tasks.resultInterrupted"), tone: "text-warn" };
    default:
      return { label: stateLabel(t, run.state), tone: "text-muted" };
  }
}

export function HistoryRunRow({
  run,
  selected,
  revealed = false,
  busy,
  onOpen,
  onRetryTask,
  onOpenRoomFiles,
}: {
  run: RunView;
  selected: boolean;
  /** 最近一次定位/选中过的行在关闭详情后仍保留可见标记，不重新滚动。 */
  revealed?: boolean;
  busy: (key: string) => boolean;
  onOpen: (trigger: HTMLElement) => void;
  onRetryTask: (task: TaskView, trigger: HTMLElement) => void;
  onOpenRoomFiles?: () => void;
}) {
  const { t, i18n } = useTranslation();
  const language = i18n.resolvedLanguage ?? i18n.language;
  const roomName = hostNameOf(t, run);
  const result = historyResultCopy(t, run);
  const runSpec = resolveRunMediaSpec(run, null);
  const retryTask = failedFinalizeTask(run) ?? failedTask(run);
  const retryBusy = retryTask
    ? busy(`retry:${retryTask.id}`) ||
      (!!retryTask.sessionId && busy(`retry-session:${retryTask.sessionId}`))
    : false;
  const retryClip = retryTask ? clipText(t, retryTask) : null;
  const retryLabel = retryTask
    ? [t(retryActionLabelKey(retryTask)), retryClip].filter(Boolean).join(" · ")
    : null;
  const resultKey = runResult(run);
  const latestIssueTask =
    resultKey === "failed" || resultKey === "partial" || resultKey === "interrupted"
      ? run.tasks
          .filter((item) => item.state === "failed" || item.state === "interrupted")
          .sort((a, b) => (b.finishedAt ?? b.startedAt) - (a.finishedAt ?? a.startedAt))
          .at(0)
      : undefined;
  const isRetryForLatest = Boolean(retryTask && latestIssueTask && retryTask.id === latestIssueTask.id);
  const resultTitle = latestIssueTask
    ? `${result.label} · ${formatTaskFailureDisplay(
        latestIssueTask.message
          ? localizedTaskText(t, language, latestIssueTask.message) ?? latestIssueTask.message
          : null,
        {
          action: isRetryForLatest && retryTask
            ? `retry_${retryTask.kind === "burn" ? "burn" : retryTask.kind === "finalize" ? "finalize" : "post"}`
            : "open_task",
          retryAllowed: isRetryForLatest,
          hasRun: true,
          taskKind: latestIssueTask.kind,
          postMode: latestIssueTask.detail,
          surface: "history",
        },
        (key, params) => (params ? t(key, params) : t(key)),
        language,
      ).fullText}`
    : result.label;
  const sizeSub = clipSummary(t, run);
  const start = formatClock(run.startedAt);
  const endAt = displayRunEnd(run);
  const end = endAt != null ? formatClock(endAt) : "—";
  const rangeTitle =
    endAt != null
      ? `${formatTime(run.startedAt)} – ${formatTime(endAt)}`
      : formatTime(run.startedAt);
  const filesAction = !retryTask && onOpenRoomFiles ? onOpenRoomFiles : undefined;
  return (
    <div
      role="row"
      tabIndex={0}
      data-run-id={run.id}
      data-selected={selected ? "true" : undefined}
      data-revealed={revealed && !selected ? "true" : undefined}
      aria-label={rowAria([roomName, run.room?.title, result.label])}
      className="tasks-row tasks-grid-row"
      onClick={(event) => onOpen(event.currentTarget)}
      onKeyDown={(event) => {
        if (event.target !== event.currentTarget) return;
        if (event.key !== "Enter" && event.key !== " ") return;
        event.preventDefault();
        onOpen(event.currentTarget);
      }}
    >
      <div role="cell" className="tasks-cell tasks-cell-host">
        <Avatar room={run.room} />
        <div className="tasks-host-text">
          <div className="tasks-host-line">
            <span className="tasks-host-name" title={roomName}>
              {roomName}
            </span>
            <MergeKindBadge run={run} />
          </div>
          <span className="tasks-host-title" title={run.room?.title}>
            {run.room?.title ?? "—"}
          </span>
        </div>
      </div>
      <div role="cell" className="tasks-cell">
        <span className="tasks-line-main" title={readablePlatform(t, run.room?.platform)}>
          {readablePlatform(t, run.room?.platform)}
        </span>
        <span
          className="tasks-line-sub tnum"
          title={run.room?.roomKey ? t("tasks.roomKeyLabel", { key: run.room.roomKey }) : "—"}
        >
          {run.room?.roomKey ? t("tasks.roomKeyLabel", { key: run.room.roomKey }) : "—"}
        </span>
      </div>
      <div role="cell" className="tasks-cell">
        <span className={cx("tasks-line-main", result.tone)} title={resultTitle}>{result.label}</span>
      </div>
      <div role="cell" className="tasks-cell tasks-cell-spec">
        <TaskSpec spec={runSpec} compact />
      </div>
      <div role="cell" className="tasks-cell tasks-cell-time">
        <span className="tasks-line-main tnum" title={rangeTitle}>
          {start} – {end}
        </span>
        <span
          className="tasks-line-sub tnum"
          title={`${t("tasks.detailDuration")} ${formatDuration(run.durationMs)}`}
        >
          {t("tasks.detailDuration")} {formatDuration(run.durationMs)}
        </span>
      </div>
      <div role="cell" className="tasks-cell tasks-cell-size">
        <span className="tasks-line-main tnum" title={formatBytes(run.bytes)}>
          {formatBytes(run.bytes)}
        </span>
        {sizeSub ? (
          <span className="tasks-line-sub" title={sizeSub}>
            {sizeSub}
          </span>
        ) : null}
      </div>
      <div
        role="cell"
        className="tasks-cell tasks-cell-actions"
        onClick={(event) => event.stopPropagation()}
        onKeyDown={(event) => event.stopPropagation()}
      >
        {retryTask && retryLabel ? (
          <RowActionButton
            label={`${retryLabel} ${roomName}`}
            disabled={retryBusy}
            onClick={(trigger) => onRetryTask(retryTask, trigger)}
          >
            <RotateCw size={13} strokeWidth={1.8} />
          </RowActionButton>
        ) : filesAction ? (
          <RowActionButton
            label={`${t("tasks.openFiles")} ${roomName}`}
            onClick={filesAction}
          >
            <FolderOpen size={14} strokeWidth={1.7} />
          </RowActionButton>
        ) : null}
        <RowActionButton
          label={`${t("tasks.detailOpen")} ${roomName}`}
          onClick={onOpen}
        >
          <PanelRightOpen size={14} strokeWidth={1.7} />
        </RowActionButton>
      </div>
    </div>
  );
}

function incidentTypeCopy(
  t: TFunction,
  incident: Incident,
  task: TaskView | undefined,
): { label: string; tone: "rec" | "warn" } {
  const tone =
    incident.code === "task_failed" || incident.code === "record_failed" ? "rec" : "warn";
  return { label: t(incidentTypeKey(incident, task)), tone };
}

export function PendingIncidentRow({
  incident,
  run,
  room: matchedRoom,
  busy,
  accountAllowed,
  incidentTitle,
  incidentDetail,
  onRetryTask,
  onOpenSettings,
  onOpenRun,
  onOpenRoom,
}: {
  incident: Incident;
  run: RunView | undefined;
  /** 按 incident.roomId + platform 从当前房间快照（或已确认匹配的 Run）解析出的房间。 */
  room?: RunRoom | null;
  busy: (key: string) => boolean;
  /** 账号入口只接受 center.platforms 中的真实平台。 */
  accountAllowed: boolean;
  incidentTitle: (incident: Incident, run: RunView | undefined, room?: RunRoom | null) => string;
  incidentDetail: (incident: Incident, context?: IncidentDetailContext) => string | null;
  onRetryTask: (task: TaskView, run?: RunView, source?: TaskListFocusSource) => void;
  onOpenSettings: (page: "account" | "storage" | "system", platform?: string) => void;
  onOpenRun: (runId: string, source?: TaskListFocusSource) => void;
  onOpenRoom: (roomId: string) => void;
}) {
  const { t, i18n } = useTranslation();
  const language = i18n.resolvedLanguage ?? i18n.language;
  const task = incident.taskId ? run?.tasks.find((item) => item.id === incident.taskId) : undefined;
  const room =
    matchedRoom && incidentRoomMatches(incident, matchedRoom)
      ? matchedRoom
      : run?.room && incidentRoomMatches(incident, run.room)
        ? run.room
        : null;
  const incidentHeading = incidentTitle(incident, run, room);
  const type = incidentTypeCopy(t, incident, task);
  const platform = incident.platform ?? room?.platform ?? run?.room?.platform ?? null;
  const kind = pendingKindOfIncident(incident);
  const heading = incidentDisplayHeading(room, incidentHeading);
  const translate = (key: string, params?: Record<string, string>) =>
    params ? t(key, params) : t(key);
  const subline = incidentSublineText(
    incident,
    { heading, incidentHeading, room },
    translate,
  );
  const isRetryIncidentAction =
    incident.action === "retry_finalize" ||
    incident.action === "retry_post" ||
    incident.action === "retry_burn";
  const retryableAction =
    isRetryIncidentAction && task?.sessionId
      ? { label: t(retryActionLabelKey(task)), task }
      : null;
  const retryAllowed =
    !!retryableAction && !!run && retryableTaskAllowed(run, retryableAction.task);
  const detailContext: IncidentDetailContext = {
    action: incident.action,
    retryAllowed,
    accountAllowed,
    hasRun: Boolean(run),
    taskKind: task?.kind ?? null,
    postMode: task?.detail ?? null,
    platform,
    roomId: incident.roomId,
    surface: "pending",
  };
  const detailParts = incidentDetailParts(
    incident,
    translate,
    (detail) => localizedTaskText(t, language, detail),
    detailContext,
    language,
  );
  const localizedDetail = detailParts?.fullText ?? incidentDetail(incident, detailContext);
  const showDetailStack = Boolean(detailParts?.summary && detailParts?.actionHint);
  const retryBusy = retryableAction
    ? busy(`retry:${retryableAction.task.id}`) ||
      (!!retryableAction.task.sessionId &&
        busy(`retry-session:${retryableAction.task.sessionId}`))
    : false;
  const retryContextTitle = retryableAction
    ? [
        retryableAction.label,
        taskKindLabel(t, retryableAction.task),
        clipText(t, retryableAction.task),
      ]
        .filter(Boolean)
        .join(" · ")
    : undefined;
  const openRun = run
    ? (trigger: Element | null) => onOpenRun(run.id, { trigger, incidentId: incident.id })
    : undefined;
  const directAction: { label: string; run: (trigger: HTMLElement) => void } | null =
    incident.action === "open_account" && accountAllowed
      ? {
          label: t("tasks.actionOpenAccount"),
          run: () => onOpenSettings("account", platform ?? undefined),
        }
      : incident.action === "open_storage"
        ? { label: t("tasks.actionOpenStorage"), run: () => onOpenSettings("storage") }
        : incident.action === "open_room" && incident.roomId
          ? { label: t("tasks.actionOpenRoom"), run: () => onOpenRoom(incident.roomId!) }
          : incident.action === "open_task" && run
            ? {
                label: t("tasks.actionOpenTask"),
                run: (trigger) => onOpenRun(run.id, { trigger, incidentId: incident.id }),
              }
            : null;
  const platformLabel = platform ? readablePlatform(t, platform) : "—";
  const incidentRoomMeta = incidentRoomMetaText(
    incident,
    { room, platform },
    translate,
  );
  const isSystemIncident =
    incident.scope === "system" ||
    incident.code === "ffmpeg_missing" ||
    incident.code === "disk_low";
  const hasDetailButton = !!run && incident.action !== "open_task";
  return (
    <div
      role="row"
      tabIndex={openRun ? 0 : undefined}
      data-run-id={run?.id}
      data-incident-id={incident.id}
      data-kind={kind}
      aria-label={rowAria([heading, subline, incidentRoomMeta, localizedDetail, type.label])}
      className={cx("tasks-row tasks-grid-row tasks-pending-row", openRun && "is-clickable")}
      onClick={(event) => openRun?.(event.currentTarget)}
      onKeyDown={(event) => {
        if (!openRun || event.target !== event.currentTarget) return;
        if (event.key !== "Enter" && event.key !== " ") return;
        event.preventDefault();
        openRun(event.currentTarget);
      }}
    >
      <div role="cell" className="tasks-cell tasks-cell-host">
        {room ? (
          <Avatar room={room} />
        ) : platform ? (
          <PlatformBadge platform={platform} size="sm" />
        ) : (
          <span className="tasks-platform-tile" aria-hidden="true">
            <TriangleAlert size={15} strokeWidth={1.7} />
          </span>
        )}
        <div className="tasks-host-text">
          <div className="tasks-host-line">
            <span className="tasks-host-name" title={heading}>
              {heading}
            </span>
          </div>
          <span className="tasks-host-title" title={subline}>
            {subline}
          </span>
        </div>
      </div>
      <div role="cell" className="tasks-cell">
        <span className="tasks-line-main" title={platformLabel}>
          {platformLabel}
        </span>
        <span className="tasks-line-sub tnum" title={incidentRoomMeta}>
          {incidentRoomMeta}
        </span>
      </div>
      <div role="cell" className="tasks-cell">
        <Chip tone={type.tone} title={type.label} className="w-fit max-w-full whitespace-normal wrap-anywhere">
          {type.label}
        </Chip>
      </div>
      <div role="cell" className="tasks-cell">
        {showDetailStack && detailParts ? (
          <div className="tasks-detail-stack" title={detailParts.fullText}>
            <span className="tasks-line-main tasks-detail-line">{detailParts.summary}</span>
            <span className="tasks-line-sub tasks-detail-hint">{detailParts.actionHint}</span>
          </div>
        ) : (
          <span className="tasks-line-main tasks-detail-clamp" title={localizedDetail ?? undefined}>
            {localizedDetail ?? "—"}
          </span>
        )}
      </div>
      <div role="cell" className="tasks-cell tasks-cell-time">
        <span
          className="tasks-line-main tnum"
          title={
            isSystemIncident
              ? `${t("tasks.detectedTime")} ${formatTime(incident.at)}`
              : formatTime(incident.at)
          }
        >
          {formatClock(incident.at)}
        </span>
        {isSystemIncident ? (
          <span className="tasks-line-sub" title={t("tasks.detectedTime")}>
            {t("tasks.detectedTime")}
          </span>
        ) : null}
      </div>
      <div
        role="cell"
        className="tasks-cell tasks-cell-actions is-text"
        onClick={(event) => event.stopPropagation()}
        onKeyDown={(event) => event.stopPropagation()}
      >
        {hasDetailButton && run ? (
          <Button
            size="sm"
            variant="ghost"
            onClick={rowButtonClick((trigger) => openRun?.(trigger))}
          >
            {t("tasks.detailOpen")}
          </Button>
        ) : null}
        {retryableAction && retryAllowed ? (
          <Button
            size="sm"
            variant="secondary"
            disabled={retryBusy}
            title={retryBusy ? t("tasks.retryBusy") : retryContextTitle}
            onClick={rowButtonClick((trigger) =>
              onRetryTask(retryableAction.task, run, { trigger, incidentId: incident.id }),
            )}
          >
            {retryableAction.label}
          </Button>
        ) : directAction ? (
          <Button size="sm" variant="secondary" onClick={rowButtonClick(directAction.run)}>
            {directAction.label}
          </Button>
        ) : null}
      </div>
    </div>
  );
}
