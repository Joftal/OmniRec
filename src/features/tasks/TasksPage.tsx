import { pollWhileVisible } from "../../lib/windowPolling";
import { onWindowVisibility } from "../../lib/ipc";
import { layerHandlesKey } from "../../lib/keyboard";
import { activateFocusTrap } from "../../lib/focusTrap";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import type { TFunction } from "i18next";
import { useTranslation } from "react-i18next";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { SearchField } from "../../components/arc/search-field/search-field";
import { Button, Chip, Switch, cx } from "../../components/ui/Controls";
import EmptyArt from "../../components/ui/EmptyArt";
import InlineEmpty from "../../components/ui/InlineEmpty";
import PageEmpty from "../../components/ui/PageEmpty";
import { PageBody, PageChip, PageShell, PageToolbar } from "../../components/ui/PageShell";
import {
  autoMergeItems,
  isTauri,
  onAutoMergeChanged,
  postCancel,
  postRetry,
  finalizeRetry,
  recordStop,
  roomsList,
  sessionBurnRetry,
  taskCenter,
  taskEventSearch,
  taskEventsExport,
  taskRunEvents,
  type AutoMergeItem,
  type Incident,
  type PlatformHealth,
  type RecordingReport,
  type RunRoom,
  type RunView,
  type TaskCenter,
  type TaskEvent,
  type TaskEventHit,
  type TaskEventSearch,
  type TaskView,
} from "../../lib/ipc";
import { useNotify } from "../../lib/notify";
import { lineText, qualityText } from "../../lib/platformText";
import { recordingCodecLabel, sourceFormatLabel } from "../../lib/codecSupport";
import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";
import { formatCountdown, useSecondsLeft } from "../../lib/countdown";
import { isProxyError } from "../../lib/appNoticeFormat";
import { usePlatformImage } from "../../lib/platformImage";
import {
  formatRestore,
  parseRestoreInfo,
} from "../monitor/restoreState";
import { usableQualityName } from "../monitor/streamChoiceText";
import { recordingTaskId } from "../monitor/liveDuration";
import { useTaskDurationMs } from "../monitor/useTaskDuration";
import {
  formatTaskMessage,
  localizeTaskMessage,
  type TaskMessageTranslate,
} from "./taskEventText";
import {
  expandTaskReportChangedIds,
  formatRunDiagnostics,
  formatTaskDetailText,
  mergedSelection,
  mergeRunKind,
  resolveClipDisplayState,
  resolveClipMediaSpec,
  resolveRunMediaSpec,
  type TaskDetailContext,
} from "./mergePresentation";
import AutoMergeTodos from "./AutoMergeTodos";
import { createAutoMergeRefresh } from "./autoMergePlan";
import { mediaSpecLabel } from "../recording/mediaSpec";
import { stripQualityMediaSuffix } from "../recording/mediaSpecCore";
import { formatActualLineLabel } from "../monitor/roomMediaSpec";
import { formatRecordingReport, reportIdForRun } from "../recording/recordingReport";
import { RecordingReportNotice } from "../recording/RecordingReportNotice";
import { useRecordingReports } from "../recording/useRecordingReports";

const HISTORY_PAGE = 100;
const HISTORY_MAX = 1_000;
const EVENT_PAGE = 200;
const HISTORY_VIEWPORT = 420;
const HISTORY_ROW = 56;
const HISTORY_OVERSCAN = 6;
const ACTIVE_RUN_STATES = new Set(["recording", "running", "finalizing", "queued"]);

/// 老数据或事件写入失败时，至少用任务结果补一条可读时间线。
/// 事件存在时永远优先真实事件，不用结果摘要覆盖更细的阶段信息。
function resultTimeline(run: RunView): TaskEvent[] {
  return run.tasks
    .map((task, index) => ({
      id: -(index + 1),
      taskId: task.id,
      runId: run.id,
      kind: task.kind,
      stage: task.stage || task.state,
      state: task.state,
      percent: task.percent,
      message: task.message || task.detail || null,
      at: task.finishedAt ?? task.startedAt,
    }))
    .sort((a, b) => a.at - b.at || a.id - b.id);
}

/** 合并两段按时间正序的事件，按 id 去重；后传入的覆盖旧状态。 */
function mergeEvents(current: TaskEvent[], incoming: TaskEvent[]): TaskEvent[] {
  const map = new Map<number, TaskEvent>();
  for (const event of current) map.set(event.id, event);
  for (const event of incoming) map.set(event.id, event);
  return [...map.values()].sort((a, b) => a.at - b.at || a.id - b.id);
}

const EMPTY_CENTER: TaskCenter = {
  generatedAt: 0,
  summary: { rooms: 0, live: 0, recording: 0, queued: 0, running: 0, failed: 0, incidents: 0 },
  platforms: [],
  system: { ffmpegOk: true, diskFreeBytes: null, diskLow: false, mediaRoot: "" },
  running: [],
  queued: [],
  history: [],
  historyHasMore: false,
  incidents: [],
};

const STAGE_KEYS: Record<string, string> = {
  record: "tasks.stageRecord",
  finalize: "tasks.stageFinalize",
  fallback: "tasks.stageFallback",
  incomplete: "tasks.stageIncomplete",
  post: "tasks.stagePost",
  burn: "tasks.stageBurn",
  commit: "tasks.stageCommit",
  merging: "tasks.stageMerging",
  splitting: "tasks.stageSplitting",
  danmaku: "tasks.stageDanmaku",
  thumbnail: "tasks.stageThumbnail",
  exporting: "tasks.stageExporting",
  postprocessing: "tasks.stagePostprocessing",
  starting: "tasks.stageStarting",
  recording: "tasks.stageRecording",
  finalizing: "tasks.stageFinalizing",
  checking_media: "tasks.stageCheckingMedia",
  internal_repair: "tasks.stageInternalRepair",
  preparing: "tasks.stagePreparing",
  converting: "tasks.stageConverting",
  validating: "tasks.stageValidating",
  committing: "tasks.stageCommitting",
  queued: "tasks.stageQueued",
  done: "tasks.stageDone",
  failed: "tasks.stageFailed",
  cancelled: "tasks.stageCancelled",
  interrupted: "tasks.stageInterrupted",
  pending: "tasks.stagePending",
  skipped: "tasks.stageSkipped",
  partial: "tasks.stagePartial",
};

const STATE_KEYS: Record<string, string> = {
  running: "tasks.stateRunning",
  active: "tasks.stateRunning",
  queued: "tasks.stateQueued",
  pending: "tasks.statePending",
  skipped: "tasks.stateSkipped",
  done: "tasks.stateDone",
  finished: "tasks.stateDone",
  failed: "tasks.stateFailed",
  cancelled: "tasks.stateCancelled",
  aborted: "tasks.stateInterrupted",
  interrupted: "tasks.stateInterrupted",
  recording: "tasks.stateRecording",
  finalizing: "tasks.stateFinalizing",
  partial: "tasks.statePartial",
};

const KIND_KEYS: Record<string, string> = {
  record: "tasks.kindRecord",
  post: "tasks.kindPost",
  remux: "tasks.kindRemux",
  merge: "tasks.kindMerge",
  danmaku: "tasks.kindDanmaku",
  burn: "tasks.kindBurn",
  finalize: "tasks.kindFinalize",
};

const INCIDENT_KEYS: Record<string, string> = {
  task_failed: "tasks.incidentTaskFailed",
  record_failed: "tasks.incidentRecordFailed",
  monitor_backoff: "tasks.incidentMonitorBackoff",
  login_expired: "tasks.incidentLoginExpired",
  ffmpeg_missing: "tasks.incidentFfmpegMissing",
  disk_low: "tasks.incidentDiskLow",
};

type Filter = "all" | "running" | "queued" | "incidents";

function formatTime(seconds: number | null | undefined): string {
  if (!seconds) return "—";
  const date = new Date(seconds * 1000);
  if (Number.isNaN(date.getTime())) return "—";
  return date.toLocaleString(undefined, {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function formatDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms <= 0) return "—";
  const total = Math.round(ms / 1000);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const mm = h > 0 ? String(m).padStart(2, "0") : String(m);
  return h > 0 ? `${h}:${mm}:${String(s).padStart(2, "0")}` : `${mm}:${String(s).padStart(2, "0")}`;
}

function formatClock(seconds: number): string {
  if (!seconds) return "—";
  const date = new Date(seconds * 1000);
  if (Number.isNaN(date.getTime())) return "—";
  return date.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit", second: "2-digit" });
}

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "—";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let index = 0;
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024;
    index += 1;
  }
  return `${value >= 100 || index === 0 ? Math.round(value) : value.toFixed(1)} ${units[index]}`;
}

function formatElapsed(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return "00:00";
  const total = Math.floor(seconds);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  return h > 0
    ? `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`
    : `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`;
}

/** 等待与重连以 deadlineMs 识别；phase=waiting 按原因区分网络等待与等待修复。 */
function recordingWaitKind(recording: RecordingInfo | null | undefined): "network" | "repair" | null {
  if (!recording) return null;
  const reason = recording.waitingReason ?? "";
  const isRepair = reason === "repair" || reason === "proxy_config" || reason === "proxy_restricted";
  const isNetwork = reason === "network" || reason === "proxy_unavailable";
  if (recording.phase === "waiting" || recording.deadlineMs != null) {
    return isRepair ? "repair" : "network";
  }
  if (isRepair) return "repair";
  if (isNetwork) return "network";
  return null;
}

function recordingPhaseLabel(t: TFunction, recording: RecordingInfo): string {
  const wait = recordingWaitKind(recording);
  if (wait) return t(wait === "repair" ? "tasks.waitingRepair" : "tasks.waitingNetwork");
  return t("tasks.recordingPhase." + (recording.phase || "recording"), {
    defaultValue: t("tasks.stateRecording"),
  });
}

function recordingQualityName(t: TFunction, recording: RecordingInfo, target: boolean): string {
  const raw = target ? recording.targetQuality : recording.quality;
  const cleaned = stripQualityMediaSuffix(raw);
  const label = usableQualityName(cleaned);
  return (label ? qualityText(label) || label : "") || t("monitor.pendingValue");
}

function taskRestoreCopy(t: TFunction, recording: RecordingInfo | null | undefined) {
  const info = parseRestoreInfo(recording);
  if (!info || !recording) return null;
  return formatRestore(
    info,
    {
      target: recordingQualityName(t, recording, true),
      actual: recordingQualityName(t, recording, false),
      line: formatActualLineLabel(recording.line, t, lineText),
    },
    (key, params) => (params ? t(key, params) : t(key)),
  );
}

function Remaining({ deadlineMs }: { deadlineMs: number | null | undefined }) {
  const { t } = useTranslation();
  const seconds = useSecondsLeft(deadlineMs);
  if (deadlineMs == null || seconds === null) return null;
  return (
    <span className="tnum text-warn">
      {t("tasks.waitingRemaining", { time: formatCountdown(seconds) })}
    </span>
  );
}

function recordingForRun(
  run: RunView,
  recordings: Record<string, RecordingInfo>,
): RecordingInfo | null {
  // 同一房间同一时刻只有一条活动录制；历史/收尾 Run 不挂当前活动快照。
  if (run.state !== "recording" || !run.room) return null;
  return recordings[run.room.id] ?? null;
}

function stageLabel(t: (key: string) => string, stage: string | null | undefined): string {
  if (!stage) return "—";
  return t(STAGE_KEYS[stage] ?? "tasks.stageUnknown");
}

function taskMessageTranslator(t: TFunction): TaskMessageTranslate {
  return (key, params) => (params ? t(key, params) : t(key));
}

function localizedTaskText(
  t: TFunction,
  language: string | undefined,
  message: string | null | undefined,
): string | null {
  return localizeTaskMessage(message, taskMessageTranslator(t), language);
}

function localizedTaskDetail(
  context: TaskDetailContext | null | undefined,
  t: TFunction,
  language: string | undefined,
): string | null {
  return formatTaskDetailText(context, taskMessageTranslator(t), {
    lang: language,
    localizeQuality: qualityText,
  });
}

/// 任务事件消息统一走纯文本渲染：291 修复结果按语言重排并拆出位置行，旧消息原样显示。
function TaskMessage({
  message,
  detailContext,
  className,
}: {
  message: string | null | undefined;
  detailContext?: TaskDetailContext | null;
  className?: string;
}) {
  const { t, i18n } = useTranslation();
  const language = i18n.resolvedLanguage ?? i18n.language;
  const formattedDetail = detailContext ? localizedTaskDetail(detailContext, t, language) : null;
  const resolvedMessage =
    formattedDetail && formattedDetail !== detailContext?.detail ? formattedDetail : message;
  const display = formatTaskMessage(
    resolvedMessage,
    taskMessageTranslator(t),
    language,
  );
  if (!display) return null;
  if (display.lines.length === 1) return <span className={className}>{display.lines[0]}</span>;
  return (
    <span className={className}>
      {display.lines.map((line, index) => (
        <span key={index} className={cx("block", index > 0 && "mt-0.5")}>
          {line}
        </span>
      ))}
    </span>
  );
}

function MergeKindBadge({ run }: { run: RunView }) {
  const { t } = useTranslation();
  const kind = mergeRunKind(run);
  if (!kind) return null;
  return (
    <Chip
      size="sm"
      tone={kind === "output" ? "accent" : "neutral"}
      className="whitespace-nowrap"
    >
      {kind === "output" ? t("tasks.mergeOutput") : t("tasks.mergeTask")}
    </Chip>
  );
}

function stateLabel(t: (key: string) => string, state: string): string {
  return t(STATE_KEYS[state] ?? "tasks.stateUnknown");
}

function stateTone(state: string): "neutral" | "accent" | "live" | "rec" | "warn" {
  switch (state) {
    case "recording":
    case "finalizing":
    case "running":
      return "accent";
    case "queued":
    case "partial":
      return "warn";
    case "done":
      return "live";
    case "failed":
      return "rec";
    case "interrupted":
      return "warn";
    default:
      return "neutral";
  }
}

function platformName(t: (key: string) => string, platform: string | null | undefined): string {
  return platform ? t("platformName." + platform) : "—";
}

function activeTask(run: RunView): TaskView | undefined {
  return run.tasks.find((task) => task.state === "running");
}

function queuedTasks(run: RunView): TaskView[] {
  return run.tasks.filter((task) => task.state === "queued");
}

function queuedTask(run: RunView): TaskView | undefined {
  return queuedTasks(run)[0];
}

function progressOf(run: RunView): number | null {
  const values = run.tasks
    .filter((task) => task.state === "running")
    .map((task) => Math.round(Number(task.percent)))
    .filter((value) => Number.isFinite(value) && value > 0);
  if (values.length === 0) return null;
  return Math.max(0, Math.min(100, Math.max(...values)));
}

function canCancel(run: RunView): TaskView | undefined {
  return run.tasks.find(
    (task) =>
      (task.state === "running" || task.state === "queued") &&
      !!task.sessionId &&
      (task.kind === "post" || task.kind === "remux" || task.kind === "burn" || task.kind === "merge"),
  );
}

function failedTask(run: RunView): TaskView | undefined {
  return run.tasks.find(
    (task) =>
      (task.state === "failed" || task.state === "interrupted") &&
      !!task.sessionId &&
      (task.kind === "burn" ||
        ((task.kind === "post" || task.kind === "remux") && run.bytes > 0)),
  );
}

/// 收尾失败可能已经重试过：先找最新一条收尾任务，只有它仍失败才允许重试。
function failedFinalizeTask(run: RunView): TaskView | undefined {
  if (!run.finalizeRetryReady) return undefined;
  const latest = run.tasks
    .filter((task) => task.kind === "finalize" && !!task.sessionId)
    .sort((a, b) => a.startedAt - b.startedAt)
    .at(-1);
  return latest && (latest.state === "failed" || latest.state === "interrupted")
    ? latest
    : undefined;
}

function clipText(t: TFunction, task: TaskView): string | null {
  if (!task.clipIndex || task.clipCount <= 1) return null;
  return t("tasks.clipOf", { index: task.clipIndex, count: task.clipCount });
}

function Avatar({ room }: { room: RunRoom | null }) {
  const src = usePlatformImage(room?.platform ?? "", room?.avatarUrl);
  const [failed, setFailed] = useState<string | null>(null);
  const name = room?.hostName?.trim() || room?.title?.trim() || "?";
  const initial = Array.from(name)[0] ?? "?";
  if (src && failed !== src) {
    return (
      <img
        referrerPolicy="no-referrer"
        src={src}
        alt=""
        className="h-9 w-9 shrink-0 rounded-full border border-line object-cover"
        onError={() => setFailed(src)}
      />
    );
  }
  return (
    <span className="flex h-9 w-9 shrink-0 items-center justify-center rounded-full border border-line bg-raised text-strong font-semibold text-muted">
      {initial}
    </span>
  );
}

const STAGE_DOT = "flex h-[18px] w-[18px] shrink-0 items-center justify-center rounded-full border text-meta font-semibold";

function stageDotTone(state: RunView["stages"][number]["state"]): string {
  switch (state) {
    case "done":
      return "border-live/40 bg-live text-accent-ink";
    case "active":
      return "border-accent bg-accent text-accent-ink";
    case "failed":
      return "border-rec bg-rec text-accent-ink";
    case "partial":
      return "border-warn/40 bg-warn text-accent-ink";
    case "cancelled":
      return "border-line bg-raised text-faint";
    default:
      return "border-line bg-surface text-faint";
  }
}

function StageRail({ run }: { run: RunView }) {
  const { t } = useTranslation();
  return (
    <div className="flex items-center gap-1.5">
      {run.stages.map((stage, index) => {
        return (
          <div key={stage.key} className={cx("flex min-w-0 items-center gap-1.5", index > 0 && "flex-1")}>
            {index > 0 ? (
              <span
                className={cx(
                  "h-px min-w-3 flex-1",
                  run.stages[index - 1]?.state === "done" ? "bg-live/35" : "bg-line",
                )}
              />
            ) : null}
            <span
              className={cx(
                STAGE_DOT,
                stageDotTone(stage.state),
              )}
              aria-hidden
            >
              {stage.state === "done"
                ? "✓"
                : stage.state === "failed"
                  ? "!"
                  : stage.state === "partial"
                    ? "~"
                    : stage.state === "active"
                      ? "•"
                      : ""}
            </span>
            <span
              className={cx(
                "shrink-0 text-caption",
                stage.state === "active"
                  ? "font-medium text-accent-text"
                  : stage.state === "failed"
                    ? "text-rec"
                    : stage.state === "partial"
                      ? "text-warn"
                      : stage.state === "done"
                      ? "text-ink-soft"
                      : "text-faint",
              )}
            >
              {stageLabel(t, stage.key)}
            </span>
          </div>
        );
      })}
    </div>
  );
}

function PlatformCard({
  health,
  active,
  onSelect,
}: {
  health: PlatformHealth;
  active: boolean;
  onSelect: () => void;
}) {
  const { t } = useTranslation();
  const levelClass =
    health.level === "error"
      ? "text-rec"
      : health.level === "warn"
        ? "text-warn"
        : health.level === "idle"
          ? "text-faint"
          : "text-live";
  const authText =
    health.auth === "ok"
      ? t("tasks.authOk")
      : health.auth === "expired"
        ? t("tasks.authExpired")
        : t("tasks.authNone");
  return (
    <button
      type="button"
      onClick={onSelect}
      aria-pressed={active}
      className={cx(
        "focus-ring min-w-0 rounded-panel border bg-surface px-3.5 py-3 text-left transition-colors",
        active ? "border-accent-line bg-accent-soft/45" : "border-line hover:border-line-strong",
      )}
    >
      <div className="flex items-center gap-2">
        <span className={cx("h-1.5 w-1.5 shrink-0 rounded-full", health.level === "error" ? "bg-rec" : health.level === "warn" ? "bg-warn" : health.level === "idle" ? "bg-faint" : "bg-live")} />
        <span className="truncate text-body font-semibold text-ink">{platformName(t, health.platform)}</span>
        <span className={cx("ml-auto shrink-0 text-meta", levelClass)}>
          {health.checking ? t("tasks.checking") : health.backoff ? t("tasks.backoff") : authText}
        </span>
      </div>
      <div className="mt-1.5 truncate text-meta text-muted">
        {t("tasks.platformStats", { rooms: health.rooms, live: health.live, recording: health.recording })}
      </div>
      <div className="mt-1 flex items-center gap-2 text-meta text-faint">
        <span className="truncate">{t("tasks.batchFollow", { count: health.batchRooms })}</span>
        {health.paused > 0 ? <span>· {t("tasks.paused", { count: health.paused })}</span> : null}
        {health.nextCheckInSecs != null ? (
          <span className="ml-auto shrink-0 tabular-nums">{formatElapsed(health.nextCheckInSecs)}</span>
        ) : null}
      </div>
    </button>
  );
}

function RunCard({
  run,
  recording,
  report,
  now,
  busy,
  onCancel,
  onStopRecording,
  onOpen,
}: {
  run: RunView;
  recording: RecordingInfo | null;
  report?: RecordingReport | null;
  now: number;
  busy: boolean;
  onCancel: (task: TaskView) => void;
  onStopRecording: () => void;
  onOpen: () => void;
}) {
  const { t, i18n } = useTranslation();
  const task = activeTask(run);
  const queued = queuedTask(run);
  const percent = progressOf(run);
  const wait = queued ? Math.max(0, now - (queued.queuedAt ?? queued.startedAt)) : 0;
  const waitKind = recordingWaitKind(recording);
  const language = i18n.resolvedLanguage ?? i18n.language;
  const durationMs = useTaskDurationMs(recording, run.durationMs);
  const restore = taskRestoreCopy(t, recording);
  const runSpec = resolveRunMediaSpec(run, recording);
  const runSpecLabel = runSpec ? mediaSpecLabel(runSpec) : null;
  const waitText =
    recording && (waitKind || (recording.phase && recording.phase !== "recording"))
      ? [
          recordingPhaseLabel(t, recording),
          waitKind
            ? t(waitKind === "repair" ? "tasks.waitingReasonRepair" : "tasks.waitingReasonNetwork")
            : null,
        ]
          .filter(Boolean)
          .join(" · ")
      : null;
  const formattedDetail = localizedTaskDetail(task, t, language);
  const detail =
    waitText ||
    localizedTaskText(t, language, task?.message) ||
    (formattedDetail && formattedDetail !== task?.detail
      ? formattedDetail
      : localizedTaskText(t, language, task?.detail)) ||
    (run.stage === "starting" ? t("tasks.actionStarting") : null) ||
    (run.stage === "finalizing" ? t("tasks.actionFinalizing") : null) ||
    (queued ? t("tasks.waitingSlot", { time: formatElapsed(wait) }) : null) ||
    t("tasks.actionWaiting");
  const clip = run.tasks.map((item) => clipText(t, item)).find(Boolean) ?? null;
  const cancelTask = canCancel(run);
  const taskId = recording ? recordingTaskId(recording) : null;
  return (
    <article
      data-task-id={taskId ?? undefined}
      className="rounded-panel border border-line bg-surface p-3.5 shadow-card"
    >
      <div className="flex items-start gap-3">
        <Avatar room={run.room} />
        <div className="min-w-0 flex-1">
          <div className="flex min-w-0 flex-wrap items-center gap-x-1.5 gap-y-0.5 text-meta text-faint">
            <span className="shrink-0">{platformName(t, run.room?.platform)}</span>
            <span>·</span>
            <span className="min-w-0 truncate">{run.room?.roomKey ?? "—"}</span>
            {runSpecLabel ? (
              <>
                <span>·</span>
                <span className="min-w-0 break-words text-muted" title={runSpecLabel}>
                  {runSpecLabel}
                </span>
              </>
            ) : null}
          </div>
          <div className="mt-0.5 flex min-w-0 items-center gap-2">
            <h3 className="min-w-0 flex-1 truncate text-strong font-semibold text-ink">
              {run.room?.hostName || run.room?.title || t("tasks.detailNoRoom")}
            </h3>
            <MergeKindBadge run={run} />
          </div>
          <p className="mt-0.5 truncate text-caption text-muted">{run.room?.title ?? "—"}</p>
        </div>
        <div className="shrink-0 text-right">
          <div className="text-caption font-medium tabular-nums text-ink-soft">{formatDuration(durationMs)}</div>
          <div className="mt-0.5 text-meta tabular-nums text-faint">{formatBytes(run.bytes)}</div>
          <div className="mt-1">
            <Chip tone={stateTone(run.state)} dot>
              {stateLabel(t, run.state)}
            </Chip>
          </div>
        </div>
      </div>

      <div className="mt-3">
        <StageRail run={run} />
      </div>

      <div className="mt-2 flex min-w-0 items-center gap-2">
        <span
          className={cx(
            "min-w-0 flex-1 truncate text-caption",
            waitKind ? "text-warn" : "text-muted",
          )}
          title={detail ?? undefined}
        >
          {detail}
        </span>
        {recording && recording.deadlineMs != null ? (
          <Remaining deadlineMs={recording.deadlineMs} />
        ) : null}
        {percent != null ? (
          <span className="shrink-0 text-meta tabular-nums text-faint">{percent}%</span>
        ) : null}
      </div>
      {restore ? (
        <div
          role="status"
          className={cx(
            "mt-1 break-words text-meta leading-4",
            restore.tone === "warn"
              ? "text-warn"
              : restore.tone === "success"
                ? "text-live"
                : "text-muted",
          )}
        >
          {restore.detail}
          {restore.meta.length > 0 ? ` · ${restore.meta.join(" · ")}` : ""}
        </div>
      ) : null}
      {report ? (
        <RecordingReportNotice report={report} variant="light" className="mt-2" />
      ) : null}
      {percent != null ? (
        <div className="mt-1.5 h-1 overflow-hidden rounded-full bg-raised">
          <div className="h-full rounded-full bg-accent transition-[width] duration-500" style={{ width: percent + "%" }} />
        </div>
      ) : null}

      <div className="mt-2 flex flex-wrap items-center gap-2">
        {clip ? <span className="rounded-full bg-raised px-2 py-0.5 text-meta tabular-nums text-muted">{clip}</span> : null}
        <span className="text-meta tabular-nums text-faint">{formatTime(run.startedAt)}</span>
        <div className="ml-auto flex flex-wrap items-center justify-end gap-1">
          {recording ? (
            <Button size="sm" variant="secondary" disabled={busy} onClick={onStopRecording}>
              {t("tasks.stopRecording")}
            </Button>
          ) : null}
          <Button size="sm" variant="ghost" onClick={onOpen}>
            {t("tasks.detailOpen")}
          </Button>
          {cancelTask ? (
            <Button size="sm" variant="secondary" disabled={busy} onClick={() => onCancel(cancelTask)}>
              {t("tasks.cancel")}
            </Button>
          ) : null}
        </div>
      </div>
    </article>
  );
}

function QueuedRow({
  run,
  now,
  busy,
  onCancel,
  onOpen,
}: {
  run: RunView;
  now: number;
  busy: boolean;
  onCancel: (task: TaskView) => void;
  onOpen: () => void;
}) {
  const { t } = useTranslation();
  const tasks = queuedTasks(run);
  const task = tasks[0];
  const wait = task ? Math.max(0, now - (task.queuedAt ?? task.startedAt)) : 0;
  const kind = task ? t(KIND_KEYS[task.kind] ?? "tasks.kindPost") : t("tasks.stateQueued");
  const clip = task ? clipText(t, task) : null;
  const runSpec = resolveRunMediaSpec(run, null);
  const runSpecLabel = runSpec ? mediaSpecLabel(runSpec) : null;
  const more = tasks.length > 1 ? ` +${tasks.length - 1}` : "";
  const waiting = t("tasks.waitingSlot", { time: formatElapsed(wait) });
  return (
    <div className="flex w-full items-center border-b border-line last:border-b-0 hover:bg-raised/50">
      <button
        type="button"
        onClick={onOpen}
        className="focus-ring flex min-w-0 flex-1 items-center gap-3 px-4 py-2.5 text-left"
      >
        <span className="h-1.5 w-1.5 shrink-0 rounded-full bg-warn" />
        <span className="min-w-0 flex-1">
          <span className="flex min-w-0 items-center gap-2">
            <span className="min-w-0 flex-1 truncate text-body text-ink">
              {run.room?.hostName || run.room?.title || t("tasks.detailNoRoom")}
            </span>
            <MergeKindBadge run={run} />
          </span>
          <span className="mt-0.5 block truncate text-meta text-faint">
            {kind}{clip ? ` · ${clip}` : ""}{runSpecLabel ? ` · ${runSpecLabel}` : ""}{more} · {waiting}
          </span>
        </span>
        <span className="w-[92px] shrink-0 truncate text-right text-meta text-faint">{platformName(t, run.room?.platform)}</span>
      </button>
      {task ? (
        <Button
          size="sm"
          variant="ghost"
          className="mr-2 shrink-0"
          disabled={busy}
          onClick={() => onCancel(task)}
        >
          {t("tasks.cancel")}
        </Button>
      ) : null}
    </div>
  );
}

function IncidentRow({
  incident,
  run,
  busy,
  onRetry,
  onOpenSettings,
  onOpenRun,
  onOpenRoom,
}: {
  incident: Incident;
  run: RunView | undefined;
  busy: boolean;
  onRetry: (task: TaskView) => void;
  onOpenSettings: (page: "account" | "storage" | "system") => void;
  onOpenRun: (run: RunView) => void;
  onOpenRoom: (roomId: string) => void;
}) {
  const { t, i18n } = useTranslation();
  const task = incident.taskId ? run?.tasks.find((item) => item.id === incident.taskId) : undefined;
  const title =
    incident.code === "login_expired"
      ? t("tasks.incidentLoginExpiredPlatform", { platform: platformName(t, incident.platform) })
      : incident.code === "monitor_backoff" || incident.code === "record_failed"
        ? run?.room?.hostName
          ? t(
              incident.code === "record_failed"
                ? "tasks.incidentRecordFailedHost"
                : "tasks.incidentMonitorBackoffHost",
              { host: run.room.hostName },
            )
          : t(INCIDENT_KEYS[incident.code] ?? "tasks.incidentUnknown")
        : incident.code === "task_failed" && task?.kind === "merge"
          ? t("tasks.incidentMergeFailed")
          : t(INCIDENT_KEYS[incident.code] ?? "tasks.incidentUnknown");
  // last_outcome 是内部枚举（failed/retry/throttled），不是给用户看的文案。
  const backoffDetail =
    incident.detail && !["failed", "retry", "throttled"].includes(incident.detail)
      ? incident.detail
      : t("tasks.incidentMonitorBackoffDetail");
  const detail =
    incident.code === "login_expired"
      ? t("tasks.incidentLoginExpiredDetail")
      : incident.code === "monitor_backoff"
        ? backoffDetail
        : incident.code === "disk_low"
          ? t("tasks.incidentDiskLowDetail")
          : incident.detail;
  const localizedDetail = localizedTaskText(
    t,
    i18n.resolvedLanguage ?? i18n.language,
    detail,
  );
  const action =
    incident.action === "retry_finalize" && task?.sessionId
      ? { label: t("tasks.retryFinalize"), run: () => onRetry(task) }
      : incident.action === "retry_post" && task?.sessionId
        ? { label: t("tasks.retry"), run: () => onRetry(task) }
        : incident.action === "retry_burn" && task?.sessionId
          ? { label: t("tasks.retryBurn"), run: () => onRetry(task) }
        : incident.action === "open_account"
        ? { label: t("tasks.actionOpenAccount"), run: () => onOpenSettings("account") }
        : incident.action === "open_storage"
          ? { label: t("tasks.actionOpenStorage"), run: () => onOpenSettings("storage") }
          : incident.action === "open_room" && incident.roomId
            ? { label: t("tasks.actionOpenRoom"), run: () => onOpenRoom(incident.roomId!) }
            : incident.action === "open_task" && run
              ? { label: t("tasks.actionOpenTask"), run: () => onOpenRun(run) }
              : null;
  return (
    <div className="flex items-start gap-3 border-b border-line px-4 py-3 last:border-b-0">
      <span
        className={cx(
          "mt-1.5 h-1.5 w-1.5 shrink-0 rounded-full",
          incident.severity === "error" ? "bg-rec" : "bg-warn",
        )}
      />
      <div className="min-w-0 flex-1">
        <div className="truncate text-body font-medium text-ink">{title}</div>
        {localizedDetail ? <div className="mt-0.5 truncate text-meta text-muted">{localizedDetail}</div> : null}
      </div>
      {action ? (
        <Button size="sm" variant="ghost" disabled={busy} onClick={action.run}>
          {action.label}
        </Button>
      ) : null}
    </div>
  );
}

function DetailDrawer({
  run,
  recording,
  report,
  events,
  eventsHasMore,
  eventsLoading,
  eventsLoadingMore,
  eventsError,
  onLoadEarlier,
  busy,
  canOpenFiles,
  onClose,
  onCancel,
  onRetry,
  onStopRecording,
  onOpenFiles,
  onCopy,
}: {
  run: RunView;
  recording: RecordingInfo | null;
  report?: RecordingReport | null;
  events: TaskEvent[];
  eventsHasMore: boolean;
  eventsLoading: boolean;
  eventsLoadingMore: boolean;
  eventsError: boolean;
  onLoadEarlier: () => Promise<boolean>;
  busy: boolean;
  canOpenFiles: boolean;
  onClose: () => void;
  onCancel: (task: TaskView) => void;
  onRetry: (task: TaskView) => void;
  onStopRecording: () => void;
  onOpenFiles: () => void;
  onCopy: () => void;
}) {
  const { t } = useTranslation();
  const cancelTask = canCancel(run);
  const waitKind = recordingWaitKind(recording);
  const durationMs = useTaskDurationMs(recording, run.durationMs);
  const restore = taskRestoreCopy(t, recording);
  const runSpec = resolveRunMediaSpec(run, recording);
  const runSpecLabel = runSpec ? mediaSpecLabel(runSpec) : null;
  const isMergeOutput = run.mediaKind === "merge" || mergeRunKind(run) === "output";
  const detailClips = Array.isArray(run.clips) ? run.clips : [];
  const waitReason = recording
    ? t(waitKind === "repair" ? "tasks.waitingReasonRepair" : "tasks.waitingReasonNetwork")
    : null;
  const showRecordingPhase = Boolean(
    recording && (waitKind || recording.deadlineMs != null || (recording.phase && recording.phase !== "recording")),
  );
  const retryTask = failedTask(run);
  const retryFinalizeTask = failedFinalizeTask(run);
  const reportId = reportIdForRun(run, recording);
  // 不再做 200 条滑动窗口：用户点「加载更早」后把已取到的全部事件留在时间线里。
  // 行本身有 content-visibility，浏览器只布局视口附近的行；这里只在插入更早页时
  // 记录并恢复滚动位置，避免用户刚翻上去就被新内容顶回底部。
  const timelineScrollRef = useRef<HTMLDivElement | null>(null);
  const panelRef = useRef<HTMLElement | null>(null);
  // 记录当前最上面一条事件在视口中的位置，而不是只记 scrollHeight：
  // 运行中的 Run 可能在加载更早页的同时从底部追加新事件，单看高度会把视口带偏。
  const timelineAnchor = useRef<{ id: number; top: number; offset: number } | null>(null);
  const resultEvents = useMemo(() => resultTimeline(run), [run]);
  const resultTaskById = useMemo(
    () => new Map(run.tasks.map((task) => [task.id, task])),
    [run.tasks],
  );
  // 只对“已结束且确实没有事件”的 Run 回退，运行中或加载中/加载失败时保持原提示。
  const usingResultEvents =
    !ACTIVE_RUN_STATES.has(run.state) &&
    events.length === 0 &&
    !eventsLoading &&
    !eventsError &&
    resultEvents.length > 0;
  const visibleTimeline = usingResultEvents ? resultEvents : events;
  const repair = events.find((event) => event.stage === "internal_repair");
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
    if (row) element.scrollTop = anchor.top + (row.offsetTop - anchor.offset);
  }, [events.length]);
  // Run id 的前缀是内部键：session:/task:/starting:。详情里不要把技术前缀直接当「场次」。
  const runRef = run.id.startsWith("session:")
    ? { label: t("tasks.detailSession"), value: run.id.slice("session:".length) }
    : run.id.startsWith("task:")
      ? { label: t("tasks.detailTask"), value: run.id.slice("task:".length) }
      : { label: t("tasks.detailStarting"), value: run.id.slice("starting:".length) };
  useEffect(() => {
    const panel = panelRef.current;
    if (!panel) return;
    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const release = activateFocusTrap(panel);
    panel.focus({ preventScroll: true });
    return () => {
      release();
      if (previous?.isConnected && !panel.contains(previous)) {
        window.requestAnimationFrame(() => {
          if (previous.isConnected) previous.focus({ preventScroll: true });
        });
      }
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

  return createPortal(
    <div className="fixed inset-0 z-50 flex justify-end">
      <button
        type="button"
        aria-label={t("tasks.close")}
        onClick={onClose}
        className="absolute inset-0 animate-fade-in bg-black/35 backdrop-blur-[2px]"
      />
      <aside
        ref={panelRef}
        data-task-id={recording ? recordingTaskId(recording) : undefined}
        role="dialog"
        aria-modal="true"
        aria-label={t("tasks.detailOpen")}
        tabIndex={-1}
        className="relative flex h-full w-[min(460px,94vw)] animate-sheet flex-col border-l border-line bg-surface shadow-pop outline-none"
      >
        <div className="flex items-start justify-between gap-3 border-b border-line px-5 py-4">
          <div className="min-w-0">
            <div className="font-mono text-meta uppercase tracking-[0.14em] text-faint">
              {t("tasks.runState", { state: stateLabel(t, run.state) })}
            </div>
            <h2 className="mt-1 truncate text-heading font-semibold text-ink">
              {run.room?.hostName || run.room?.title || t("tasks.detailNoRoom")}
            </h2>
            <p className="mt-0.5 truncate text-caption text-muted">
              {platformName(t, run.room?.platform)} · {run.room?.roomKey ?? "—"}
            </p>
          </div>
          <div className="flex shrink-0 items-center gap-1">
            <Button size="sm" variant="ghost" onClick={onCopy}>
              {t("tasks.copyDiagnostics")}
            </Button>
            <button
              type="button"
              onClick={onClose}
              aria-label={t("tasks.close")}
              className="focus-ring flex h-7 w-7 shrink-0 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink"
            >
              ×
            </button>
          </div>
        </div>

        <div ref={timelineScrollRef} className="min-h-0 flex-1 overflow-auto px-5 py-4">
          <div className="flex flex-wrap items-center gap-2">
            <Chip tone={stateTone(run.state)} dot>
              {stateLabel(t, run.state)}
            </Chip>
            <MergeKindBadge run={run} />
            {run.stage !== run.state ? (
              <span className="text-caption text-muted">{stageLabel(t, run.stage)}</span>
            ) : null}
            <span className="ml-auto text-meta tabular-nums text-faint">{formatTime(run.startedAt)}</span>
          </div>

          {repair?.message ? (
            <div className="mt-2 rounded-panel border border-line bg-surface px-3 py-2 text-caption text-ink">
              <TaskMessage message={repair.message} className="break-words" />
            </div>
          ) : null}

          {recording && showRecordingPhase ? (
            <div className="mt-2 flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 rounded-panel border border-warn/30 bg-warn/10 px-3 py-2 text-caption text-warn">
              <span className="font-medium">{recordingPhaseLabel(t, recording)}</span>
              {waitKind ? <span className="min-w-0 truncate">· {waitReason}</span> : null}
              {recording.deadlineMs != null ? (
                <span className="ml-auto">
                  <Remaining deadlineMs={recording.deadlineMs} />
                </span>
              ) : null}
            </div>
          ) : null}

          {restore ? (
            <div
              role="status"
              className={cx(
                "mt-2 rounded-panel border px-3 py-2 text-caption leading-4",
                restore.tone === "success"
                  ? "border-live/25 bg-live/10 text-live"
                  : restore.tone === "warn"
                    ? "border-warn/30 bg-warn/10 text-warn"
                    : "border-line bg-raised/40 text-ink-soft",
              )}
            >
              <div className="break-words">{restore.detail}</div>
              {restore.meta.length > 0 ? (
                <div className="mt-0.5 text-meta text-muted">{restore.meta.join(" · ")}</div>
              ) : null}
            </div>
          ) : null}

          {reportId ? (
            <RecordingReportNotice report={report} variant="light" detail className="mt-2" />
          ) : null}

          <div className="mt-3 grid grid-cols-3 gap-2 rounded-panel border border-line bg-canvas/40 px-3 py-2.5">
            <div>
              <div className="text-meta text-faint">{t("tasks.detailDuration")}</div>
              <div className="mt-0.5 text-body font-medium tabular-nums text-ink">{formatDuration(durationMs)}</div>
            </div>
            <div>
              <div className="text-meta text-faint">{t("tasks.detailBytes")}</div>
              <div className="mt-0.5 text-body font-medium tabular-nums text-ink">{formatBytes(run.bytes)}</div>
            </div>
            <div>
              <div className="text-meta text-faint">{t("tasks.detailEnded")}</div>
              <div className="mt-0.5 text-body font-medium tabular-nums text-ink">{formatTime(run.endedAt)}</div>
            </div>
          </div>

          {runSpecLabel || recording ? (
            <div className="mt-2 overflow-hidden rounded-panel border border-line bg-canvas/40">
              {runSpecLabel ? (
                <div className="flex items-start gap-3 px-3 py-2">
                  <span className="w-[96px] shrink-0 text-meta text-faint">
                    {isMergeOutput ? t("tasks.detailOutputSpec") : t("tasks.detailSpec")}
                  </span>
                  <span className="min-w-0 flex-1 break-words text-right text-caption text-ink">
                    {runSpecLabel}
                  </span>
                </div>
              ) : null}
              {recording ? (
                <>
                  <div className={cx("flex items-start gap-3 px-3 py-2", runSpecLabel && "border-t border-line")}>
                    <span className="w-[96px] shrink-0 text-meta text-faint">{t("tasks.detailTargetQuality")}</span>
                    <span className="min-w-0 flex-1 break-words text-right text-caption text-ink-soft">
                      {recordingQualityName(t, recording, true)}
                    </span>
                  </div>
                  <div className="flex items-start gap-3 border-t border-line px-3 py-2">
                    <span className="w-[96px] shrink-0 text-meta text-faint">{t("tasks.detailLine")}</span>
                    <span className="min-w-0 flex-1 break-words text-right text-caption text-ink-soft">
                      {formatActualLineLabel(recording.line, t, lineText)}
                    </span>
                  </div>
                  <div className="flex items-start gap-3 border-t border-line px-3 py-2">
                    <span className="w-[96px] shrink-0 text-meta text-faint">{t("tasks.detailCodec")}</span>
                    <span className="min-w-0 flex-1 break-words text-right text-caption text-ink-soft">
                      {recordingCodecLabel(recording.codec) || t("monitor.pendingValue")}
                    </span>
                  </div>
                  <div className="flex items-start gap-3 border-t border-line px-3 py-2">
                    <span className="w-[96px] shrink-0 text-meta text-faint">{t("tasks.detailSourceFormat")}</span>
                    <span className="min-w-0 flex-1 break-words text-right text-caption text-ink-soft">
                      {sourceFormatLabel(recording.sourceFormat) || t("monitor.pendingValue")}
                    </span>
                  </div>
                </>
              ) : null}
            </div>
          ) : null}

          {detailClips.length > 0 ? (
            <section className="mt-4">
              <div className="flex items-baseline gap-2">
                <h3 className="text-body font-semibold text-ink">{t("tasks.detailClips")}</h3>
                <span className="text-meta tabular-nums text-faint">{detailClips.length}</span>
              </div>
              <div className="mt-2 overflow-hidden rounded-panel border border-line">
                {detailClips.map((clip) => {
                  const clipLabel =
                    detailClips.length > 1
                      ? t("tasks.clipOf", { index: clip.clipIndex, count: detailClips.length })
                      : t("tasks.detailClipItem", { index: clip.clipIndex });
                  const clipSpec = mediaSpecLabel(resolveClipMediaSpec(clip, recording));
                  const clipDisplay = resolveClipDisplayState(run, clip, recording);
                  return (
                    <div
                      key={clip.sessionId}
                      className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1 border-b border-line px-3 py-2 last:border-b-0"
                    >
                      <span className="shrink-0 text-caption font-medium tabular-nums text-ink">
                        {clipLabel}
                      </span>
                      {clipDisplay.active ? (
                        <Chip size="sm" tone="accent" className="shrink-0 whitespace-nowrap">
                          {t("tasks.stateRecording")}
                        </Chip>
                      ) : clipDisplay.state === "finalizing" ? (
                        <Chip size="sm" tone="accent" className="shrink-0 whitespace-nowrap">
                          {t("tasks.stateFinalizing")}
                        </Chip>
                      ) : clipDisplay.state ? (
                        <span
                          className={cx(
                            "shrink-0 text-meta",
                            clipDisplay.state === "failed"
                              ? "text-rec"
                              : clipDisplay.state === "interrupted" || clipDisplay.state === "partial"
                                ? "text-warn"
                                : "text-faint",
                          )}
                        >
                          {stateLabel(t, clipDisplay.state)}
                        </span>
                      ) : null}
                      <span
                        className="ml-auto min-w-0 break-words text-right text-caption text-ink-soft"
                        title={clipSpec}
                      >
                        {clipSpec}
                      </span>
                    </div>
                  );
                })}
              </div>
            </section>
          ) : null}

          <section className="mt-5">
            <h3 className="text-body font-semibold text-ink">{t("tasks.detailStages")}</h3>
            <div className="mt-2 space-y-0">
              {run.stages.map((stage, index) => {
                const tone = stageDotTone(stage.state);
                return (
                  <div key={stage.key} className="flex gap-3">
                    <div className="flex flex-col items-center">
                      <span className={cx(STAGE_DOT, tone)}>
                        {stage.state === "done"
                          ? "✓"
                          : stage.state === "failed"
                            ? "!"
                            : stage.state === "partial"
                              ? "~"
                              : stage.state === "active"
                                ? "•"
                                : index + 1}
                      </span>
                      {index < run.stages.length - 1 ? <span className="my-1 w-px flex-1 bg-line" /> : null}
                    </div>
                    <div className="min-w-0 flex-1 pb-4">
                      <div className="flex items-baseline gap-2">
                        <span className="text-body font-medium text-ink">{stageLabel(t, stage.key)}</span>
                        <span className="text-meta text-faint">{t(STATE_KEYS[stage.state] ?? "tasks.stateUnknown")}</span>
                        {stage.percent != null ? <span className="ml-auto text-meta tabular-nums text-faint">{stage.percent}%</span> : null}
                      </div>
                      {stage.detail ? (
                        <TaskMessage
                          message={stage.detail}
                          detailContext={{ kind: stage.key, stage: stage.key, state: stage.state, detail: stage.detail }}
                          className="mt-0.5 block whitespace-pre-line break-words text-meta leading-4 text-muted"
                        />
                      ) : null}
                    </div>
                  </div>
                );
              })}
            </div>
          </section>

          <section className="mt-4">
            <h3 className="text-body font-semibold text-ink">{t("tasks.detailTimeline")}</h3>
            <div className="mt-2">
              {visibleTimeline.length > 0 ? (
                <div className="mb-2 flex items-center gap-1.5">
                  {!usingResultEvents && eventsHasMore ? (
                    <Button size="sm" variant="ghost" disabled={eventsLoadingMore} onClick={() => void loadOlder()}>
                      {eventsLoadingMore ? t("tasks.timelineLoadingEarlier") : t("tasks.timelineLoadEarlier")}
                    </Button>
                  ) : null}
                  <span className="ml-auto text-meta tabular-nums text-faint">
                    {usingResultEvents
                      ? t("tasks.timelineFromResult")
                      : t("tasks.timelineLoaded", { n: events.length })}
                  </span>
                </div>
              ) : null}
              {eventsError && events.length > 0 ? (
                <div className="mb-2 text-caption text-muted">{t("tasks.timelineError")}</div>
              ) : null}
              {events.length === 0 && eventsLoading ? (
                <div className="px-1 py-2 text-caption text-faint">{t("tasks.timelineLoading")}</div>
              ) : events.length === 0 && eventsError ? (
                <div className="px-1 py-2 text-caption text-muted">{t("tasks.timelineError")}</div>
              ) : visibleTimeline.length === 0 ? (
                <div className="px-1 py-2 text-caption text-faint">{t("tasks.timelineEmpty")}</div>
              ) : (
                visibleTimeline.map((event, index) => {
                  const tone =
                    event.state === "failed"
                      ? "bg-rec"
                      : event.state === "partial"
                        ? "bg-warn"
                        : event.state === "done"
                          ? "bg-live"
                          : event.state === "queued"
                            ? "bg-line-strong"
                            : "bg-accent";
                  return (
                    <div
                      key={event.id}
                      data-event-id={event.id}
                      className="flex gap-2.5"
                      style={{ contentVisibility: "auto", containIntrinsicSize: "auto 44px" }}
                    >
                      <div className="flex flex-col items-center">
                        <span className={cx("mt-1.5 h-1.5 w-1.5 shrink-0 rounded-full", tone)} />
                        {index < visibleTimeline.length - 1 ? <span className="my-1 w-px flex-1 bg-line" /> : null}
                      </div>
                      <div className="min-w-0 flex-1 pb-2.5">
                        <div className="flex items-baseline gap-2">
                          <span className="text-caption font-medium text-ink">
                            {stageLabel(t, event.stage)}
                          </span>
                          <span className="text-meta text-faint">{stateLabel(t, event.state)}</span>
                          {event.percent > 0 && event.percent < 100 ? (
                            <span className="text-meta tabular-nums text-faint">{event.percent}%</span>
                          ) : null}
                          <span className="ml-auto shrink-0 text-meta tabular-nums text-faint">
                            {formatClock(event.at)}
                          </span>
                        </div>
                        {event.message ? (
                          <TaskMessage
                            message={event.message}
                            detailContext={
                              usingResultEvents && !resultTaskById.get(event.taskId)?.message
                                ? resultTaskById.get(event.taskId)
                                : null
                            }
                            className="mt-0.5 block whitespace-pre-line break-words text-meta leading-4 text-muted"
                          />
                        ) : null}
                      </div>
                    </div>
                  );
                })
              )}
            </div>
          </section>

          <section className="mt-4">
            <h3 className="text-body font-semibold text-ink">{t("tasks.detailTasks")}</h3>
            <div className="mt-2 overflow-hidden rounded-panel border border-line">
              {run.tasks.length === 0 ? (
                <div className="px-3 py-3 text-caption text-faint">{t("tasks.detailNoTasks")}</div>
              ) : (
                run.tasks.map((task) => (
                  <div key={task.id} className="border-b border-line px-3 py-2.5 last:border-b-0">
                    <div className="flex items-center gap-2">
                      <span className="shrink-0 rounded-full bg-raised px-2 py-0.5 text-meta text-muted">
                        {t(KIND_KEYS[task.kind] ?? "tasks.kindPost")}
                      </span>
                      <span className="min-w-0 flex-1 truncate text-caption text-ink" title={task.title}>
                        {task.title}
                      </span>
                      <span className="shrink-0 text-meta text-faint">{stateLabel(t, task.state)}</span>
                    </div>
                    <div className="mt-1 flex items-start gap-2 text-meta text-faint">
                      {clipText(t, task) ? <span className="shrink-0 tabular-nums">{clipText(t, task)}</span> : null}
                      <span className="min-w-0 flex-1 whitespace-pre-line break-words text-muted">
                        {task.message || task.detail ? (
                          <TaskMessage
                            message={task.message || task.detail}
                            detailContext={task.message ? null : task}
                          />
                        ) : (
                          stageLabel(t, task.stage)
                        )}
                      </span>
                      {task.percent > 0 ? <span className="shrink-0 tabular-nums">{task.percent}%</span> : null}
                    </div>
                  </div>
                ))
              )}
            </div>
          </section>

          <section className="mt-4">
            <h3 className="text-body font-semibold text-ink">{t("tasks.detailContext")}</h3>
            <dl className="mt-2 space-y-2 text-caption">
              <div className="flex gap-3">
                <dt className="w-[64px] shrink-0 text-faint">{runRef.label}</dt>
                <dd className="min-w-0 flex-1 break-all text-muted">{runRef.value}</dd>
              </div>
              <div className="flex gap-3">
                <dt className="w-[64px] shrink-0 text-faint">{t("tasks.detailStarted")}</dt>
                <dd className="min-w-0 flex-1 text-muted">{formatTime(run.startedAt)}</dd>
              </div>
              <div className="flex gap-3">
                <dt className="w-[64px] shrink-0 text-faint">{t("tasks.detailRoom")}</dt>
                <dd className="min-w-0 flex-1 break-all text-muted">{run.room?.id ?? "—"}</dd>
              </div>
            </dl>
          </section>
        </div>

        <div className="flex flex-wrap items-center gap-2 border-t border-line px-5 py-3">
          {canOpenFiles ? (
            <Button size="sm" variant="secondary" onClick={onOpenFiles}>
              {t("tasks.openFiles")}
            </Button>
          ) : null}
          <div className="ml-auto flex flex-wrap items-center justify-end gap-2">
            {recording ? (
              <Button size="sm" variant="secondary" disabled={busy} onClick={onStopRecording}>
                {t("tasks.stopRecording")}
              </Button>
            ) : null}
            {retryFinalizeTask ? (
              <Button
                size="sm"
                variant="secondary"
                disabled={busy}
                onClick={() => onRetry(retryFinalizeTask)}
              >
                {t("tasks.retryFinalize")}
              </Button>
            ) : null}
            {retryTask ? (
              <Button size="sm" variant="secondary" disabled={busy} onClick={() => onRetry(retryTask)}>
                {retryTask.kind === "burn" ? t("tasks.retryBurn") : t("tasks.retry")}
              </Button>
            ) : null}
            {cancelTask ? (
              <Button size="sm" variant="secondary" disabled={busy} onClick={() => onCancel(cancelTask)}>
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

function EventSearchDialog({
  open,
  onOpenChange,
  initialPlatform,
  onOpenFiles,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  initialPlatform: string | null;
  onOpenFiles?: (roomId: string) => void;
}) {
  const { t, i18n } = useTranslation();
  const notify = useNotify();
  const [query, setQuery] = useState("");
  const [onlyFailed, setOnlyFailed] = useState(false);
  const [platform, setPlatform] = useState<string | null>(initialPlatform);
  const [result, setResult] = useState<TaskEventSearch | null>(null);
  const [loading, setLoading] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [failed, setFailed] = useState(false);
  const seq = useRef(0);
  const searchTimer = useRef<number | undefined>(undefined);
  const exportLock = useRef(false);
  const wasOpen = useRef(false);

  // 每次打开都从当前平台筛选开始，但不要在输入过程中被外部筛选重置。
  useLayoutEffect(() => {
    if (open && !wasOpen.current) {
      setQuery("");
      setOnlyFailed(false);
      setPlatform(initialPlatform);
      setResult(null);
      setFailed(false);
    }
    wasOpen.current = open;
  }, [open, initialPlatform]);

  const runSearch = useCallback(async () => {
    if (!isTauri()) return;
    window.clearTimeout(searchTimer.current);
    const id = ++seq.current;
    setLoading(true);
    setFailed(false);
    setResult(null);
    try {
      const next = await taskEventSearch(query, onlyFailed, platform);
      if (id === seq.current) setResult(next);
    } catch {
      if (id === seq.current) setFailed(true);
    } finally {
      if (id === seq.current) setLoading(false);
    }
  }, [query, onlyFailed, platform]);

  useLayoutEffect(() => {
    setResult(null);
    setFailed(false);
    setLoading(false);
    if (!open || !isTauri()) return;
    searchTimer.current = window.setTimeout(() => void runSearch(), 250);
    return () => {
      ++seq.current;
      window.clearTimeout(searchTimer.current);
    };
  }, [open, runSearch]);

  const exportCsv = async () => {
    if (!isTauri() || !open || !result?.total || loading || failed || exportLock.current) return;
    const id = seq.current;
    exportLock.current = true;
    setExporting(true);
    try {
      const { save } = await import("@tauri-apps/plugin-dialog");
      const stamp = new Date().toISOString().slice(0, 10);
      const path = await save({
        defaultPath: `omnirec-events-${stamp}.csv`,
        filters: [{ name: "CSV", extensions: ["csv"] }],
      });
      if (typeof path !== "string" || !path || id !== seq.current) return;
      const result = await taskEventsExport(path, query, onlyFailed, platform, i18n.language);
      if (result.total > result.written) {
        notify.warning(
          t("tasks.eventSearchExportTruncated", { written: result.written, total: result.total }),
        );
      } else {
        notify.success(t("tasks.eventSearchExported", { n: result.written }));
      }
    } catch (err) {
      notify.error(err);
    } finally {
      exportLock.current = false;
      setExporting(false);
    }
  };

  const platforms: Array<string | null> = [null, "bilibili", "douyu", "douyin", "huya"];
  const hitLabel = (hit: TaskEventHit) =>
    hit.hostName || hit.roomTitle || t("tasks.eventSearchNoRoom");

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        title={t("tasks.eventSearchTitle")}
        description={t("tasks.eventSearchHint")}
        size="lg"
        enterScale={1}
      >
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (!loading) void runSearch();
          }}
          className="flex gap-2"
        >
          <SearchField
            autoFocus
            label={t("tasks.eventSearchPlaceholder")}
            hideLabel
            value={query}
            onValueChange={setQuery}
            placeholder={t("tasks.eventSearchPlaceholder")}
            clearLabel={t("common.clear")}
            spellCheck={false}
            rootClassName="min-w-0 flex-1"
          />
          <Button
            size="md"
            type="submit"
            variant="primary"
            loading={loading}
            loadingLabel={t("tasks.eventSearchLoading")}
            disabled={loading}
          >
            {t("tasks.eventSearchAction")}
          </Button>
        </form>

        <div className="mt-3 flex flex-wrap items-center gap-2">
          {platforms.map((item) => (
            <PageChip key={item ?? "all"} active={platform === item} onClick={() => setPlatform(item)}>
              {item ? platformName(t, item) : t("tasks.eventSearchAllPlatforms")}
            </PageChip>
          ))}
          <label className="ml-1 flex items-center gap-2 text-caption text-muted">
            <Switch
              checked={onlyFailed}
              onChange={setOnlyFailed}
              label={t("tasks.eventSearchOnlyFailed")}
            />
            {t("tasks.eventSearchOnlyFailed")}
          </label>
          <Button
            size="sm"
            variant="secondary"
            className="ml-auto"
            loading={exporting}
            loadingLabel={t("tasks.eventSearchExporting")}
            disabled={!result || result.total === 0 || exporting || loading}
            onClick={() => void exportCsv()}
          >
            {t("tasks.eventSearchExport")}
          </Button>
        </div>

        <div className="mt-3 flex items-baseline justify-between gap-3">
          <span className="text-caption text-muted">
            {result
              ? t("tasks.eventSearchCount", { total: result.total, shown: result.hits.length })
              : t("tasks.eventSearchLoading")}
          </span>
          {failed ? <span className="text-caption text-rec">{t("tasks.eventSearchError")}</span> : null}
        </div>

        {/* 固定结果区高度，加载和结果到达时弹窗不抽高。 */}
        <div className="mt-2 h-[42vh] max-h-[420px] min-h-[200px] overflow-auto rounded-panel border border-line bg-surface">
          {!result ? (
            <div className="flex h-full items-center justify-center px-4 text-center text-body text-faint">
              {failed ? t("tasks.eventSearchError") : t("tasks.eventSearchLoading")}
            </div>
          ) : result.hits.length === 0 ? (
            <div className="flex h-full items-center justify-center px-4 text-center text-body text-faint">
              {t("tasks.eventSearchEmpty")}
            </div>
          ) : null}
          {result?.hits.map((hit) => {
            const message = hit.message
              ? formatTaskMessage(
                  hit.message,
                  taskMessageTranslator(t),
                  i18n.resolvedLanguage ?? i18n.language,
                )
              : null;
            return (
              <div
                key={hit.id}
                className="flex items-start gap-3 border-b border-line px-3 py-2.5 last:border-b-0"
              >
                <div className="w-[86px] shrink-0 pt-0.5 font-mono text-meta tabular-nums text-faint">
                  {formatTime(hit.at)}
                </div>
                <div className="min-w-0 flex-1">
                  <div className="flex min-w-0 items-center gap-2 text-caption">
                    <span className="shrink-0 text-faint">{platformName(t, hit.platform)}</span>
                    <span className="min-w-0 truncate font-medium text-ink" title={hitLabel(hit)}>
                      {hitLabel(hit)}
                    </span>
                    <span className="shrink-0 text-meta text-faint">
                      {stageLabel(t, hit.stage)} · {stateLabel(t, hit.state)}
                      {hit.percent > 0 && hit.percent < 100 ? ` ${hit.percent}%` : ""}
                    </span>
                  </div>
                  <div
                    className="mt-0.5 whitespace-pre-line break-words text-caption leading-5 text-ink-soft"
                    title={message?.text ?? undefined}
                  >
                    {message
                      ? message.lines.map((line, index) => (
                          <span
                            key={index}
                            className={cx("block", index > 0 && "mt-0.5 text-muted")}
                          >
                            {line}
                          </span>
                        ))
                      : "—"}
                  </div>
                  <div className="mt-0.5 truncate font-mono text-meta text-faint">
                    {hit.runId ?? hit.taskId}
                  </div>
                </div>
                {hit.roomId && onOpenFiles ? (
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => {
                      onOpenChange(false);
                      onOpenFiles(hit.roomId!);
                    }}
                  >
                    {t("tasks.eventSearchFiles")}
                  </Button>
                ) : null}
              </div>
            );
          })}
        </div>
      </DialogContent>
    </Dialog>
  );
}

export default function TasksPage({
  seed,
  onSeedApplied,
  onOpenSettings,
  onOpenRoomFiles,
  onOpenMonitor,
  onOpenRoom,
}: {
  seed?: { roomId: string; nonce: number } | null;
  onSeedApplied?: () => void;
  onOpenSettings?: (page: "account" | "storage" | "system") => void;
  onOpenRoomFiles?: (roomId: string) => void;
  onOpenMonitor?: () => void;
  onOpenRoom?: (roomId: string) => void;
}) {
  const { t } = useTranslation();
  const notify = useNotify();
  const [center, setCenter] = useState<TaskCenter>(EMPTY_CENTER);
  const [allAutoMergeTodos, setAutoMergeTodos] = useState<AutoMergeItem[]>([]);
  const [recordings, setRecordings] = useState<Record<string, RecordingInfo>>({});
  const [loaded, setLoaded] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [filter, setFilter] = useState<Filter>("all");
  const [platformFilter, setPlatformFilter] = useState<string | null>(null);
  const [roomFilter, setRoomFilter] = useState<string | null>(null);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [searchOpen, setSearchOpen] = useState(false);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [historyLimit, setHistoryLimit] = useState(HISTORY_PAGE);
  const [loadingMore, setLoadingMore] = useState(false);
  const [historyScrollTop, setHistoryScrollTop] = useState(0);
  const historyScrollRef = useRef<HTMLDivElement | null>(null);
  const historyLimitRef = useRef(HISTORY_PAGE);
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  // 烧录重试是数分钟的后台任务；不需要全局 busy 锁，但必须防同一张卡连点。
  const burnRetryRef = useRef(new Set<string>());
  const loadingMoreRef = useRef(false);
  const loadErrorShown = useRef(false);
  const loadSeq = useRef(0);
  const appliedLoadSeq = useRef(0);
  const settledLoadSeq = useRef(0);

  useEffect(() => {
    setHistoryScrollTop(0);
    historyScrollRef.current?.scrollTo({ top: 0 });
  }, [platformFilter, roomFilter, filter]);

  useEffect(() => {
    if (!seed) return;
    setRoomFilter(seed.roomId);
    setFilter("all");
    onSeedApplied?.();
    // 只响应新的跳转请求，避免 onSeedApplied 每次渲染换引用导致循环。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [seed?.nonce]);

  const load = useCallback(async (limit = historyLimitRef.current) => {
    if (!isTauri()) {
      setLoaded(true);
      return { ok: true, stale: false };
    }
    // 轮询可能跑得比查询快。先展示已完成的快照，只拒绝比已展示结果旧的响应。
    const seq = ++loadSeq.current;
    try {
      const [next, roomViews, mergeTodos] = await Promise.all([
        taskCenter(limit),
        roomsList().catch(() => null),
        autoMergeItems().catch(() => null),
      ]);
      if (!mountedRef.current || seq <= appliedLoadSeq.current) return { ok: false, stale: true };
      appliedLoadSeq.current = seq;
      setCenter(next);
      if (mergeTodos) setAutoMergeTodos(mergeTodos);
      setSelectedId((current) => mergedSelection(current, next.history));
      if (roomViews) {
        const map: Record<string, RecordingInfo> = {};
        for (const view of roomViews) {
          if (view.recording) map[view.room.id] = view.recording;
        }
        setRecordings(map);
      }
      setLoadFailed(false);
      loadErrorShown.current = false;
      return { ok: true, stale: false };
    } catch (err) {
      if (!mountedRef.current || seq <= appliedLoadSeq.current) return { ok: false, stale: true };
      if (appliedLoadSeq.current === 0) setLoadFailed(true);
      if (seq > settledLoadSeq.current && !loadErrorShown.current) {
        loadErrorShown.current = true;
        if (!isProxyError(err)) notify.error(err);
      }
      return { ok: false, stale: false };
    } finally {
      if (mountedRef.current && seq > settledLoadSeq.current) {
        settledLoadSeq.current = seq;
        setLoaded(true);
      }
    }
  }, [notify]);

  useEffect(() => {
    void load();
    if (!isTauri()) return;
    const stopPolling = pollWhileVisible(load, 2000, onWindowVisibility);
    return () => stopPolling();
  }, [load]);

  // 自动合并事件只在前台合并成一次刷新；后台不反复补刷，回到前台由可见性轮询刷新。
  const autoMergeRefreshRef = useRef<ReturnType<typeof createAutoMergeRefresh> | null>(null);
  const windowVisibleRef = useRef(true);
  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    let offEvent: (() => void) | undefined;
    let offVisibility: (() => void) | undefined;
    windowVisibleRef.current = true;
    const refresher = createAutoMergeRefresh(
      () => {
        if (!disposed) void load();
      },
      {
        isBackground: () => document.hidden || !windowVisibleRef.current,
        timers: {
          setTimeout: (handler, ms) => window.setTimeout(handler, ms),
          clearTimeout: (handle) => window.clearTimeout(handle),
        },
      },
    );
    autoMergeRefreshRef.current = refresher;
    void onWindowVisibility((visible) => {
      if (disposed) return;
      windowVisibleRef.current = visible;
      refresher.setBackground(!visible);
    })
      .then((off) => {
        if (disposed) off();
        else offVisibility = off;
      })
      .catch(() => undefined);
    void onAutoMergeChanged(() => {
      if (!disposed) refresher.trigger();
    })
      .then((off) => {
        if (disposed) off();
        else offEvent = off;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      if (autoMergeRefreshRef.current === refresher) autoMergeRefreshRef.current = null;
      refresher.dispose();
      offEvent?.();
      offVisibility?.();
    };
  }, [load]);

  const refreshAutoMerge = useCallback(() => {
    const current = autoMergeRefreshRef.current;
    if (current) current.triggerNow();
    else void load();
  }, [load]);

  // 历史分页：先拿 100 场，按钮每次多取 100 场；轮询始终沿用当前已展开的数量，
  // 避免加载更多后下一次轮询又缩回 100 场。
  const loadMore = useCallback(async () => {
    // 双击「加载更多」时两次点击都会进到这里；用 ref 而不是 state 拦截，
    // 避免第二次在 setLoadingMore 生效前又把上限推进一页。
    if (loadingMoreRef.current) return;
    const previous = historyLimitRef.current;
    const next = Math.min(previous + HISTORY_PAGE, HISTORY_MAX);
    if (next <= previous) return;
    historyLimitRef.current = next;
    setHistoryLimit(next);
    setLoadingMore(true);
    loadingMoreRef.current = true;
    try {
      const result = await load(next);
      // 请求真的失败时把上限退回：否则下一次点击会从 200 直接跳到 300，
      // 中间那一页被永久跳过。旧快照（stale）说明另一拍已经用新上限取到数据，
      // 保留推进后的值，等下一拍继续。
      if (!result.ok && !result.stale) {
        historyLimitRef.current = previous;
        setHistoryLimit(previous);
      }
    } finally {
      loadingMoreRef.current = false;
      setLoadingMore(false);
    }
  }, [load]);

  const allRuns = useMemo(() => [...center.running, ...center.history], [center.running, center.history]);
  const selected = useMemo(() => allRuns.find((run) => run.id === selectedId) ?? null, [allRuns, selectedId]);

  const matches = useCallback(
    (run: RunView) =>
      (!platformFilter || run.room?.platform === platformFilter) &&
      (!roomFilter || run.room?.id === roomFilter),
    [platformFilter, roomFilter],
  );

  // 筛选变化后，已经打开的抽屉如果不再属于当前筛选，就关掉，避免
  // 背景列表显示斗鱼、右侧却还挂着哔哩哔哩的 Run。
  useEffect(() => {
    if (selectedId && (!selected || !matches(selected))) setSelectedId(null);
  }, [matches, selected, selectedId]);

  // 时间线按需读取：首屏不再携带上千场的事件。抽屉打开时先取最近 200 条，
  // 之后只有运行中的 Run 每 5 秒刷新；已结束的 Run 只取一次，避免无意义轮询。
  const [detailEvents, setDetailEvents] = useState<TaskEvent[]>([]);
  const [detailEventsHasMore, setDetailEventsHasMore] = useState(false);
  const [detailEventsLoading, setDetailEventsLoading] = useState(false);
  const [detailEventsLoadingMore, setDetailEventsLoadingMore] = useState(false);
  const [detailEventsError, setDetailEventsError] = useState(false);
  const detailActive = selected ? ACTIVE_RUN_STATES.has(selected.state) : false;
  const selectedIdRef = useRef(selectedId);
  selectedIdRef.current = selectedId;
  const lastDetailRun = useRef<string | null>(null);
  const detailAfter = useRef<number | null>(null);
  const detailBefore = useRef<TaskEvent | undefined>(undefined);
  const detailScope = useRef(0);
  useLayoutEffect(() => () => { detailScope.current += 1; }, [selectedId]);
  useEffect(() => {
    if (!selectedId || !isTauri()) {
      lastDetailRun.current = null;
      setDetailEvents([]);
      setDetailEventsHasMore(false);
      setDetailEventsLoading(false);
      setDetailEventsLoadingMore(false);
      setDetailEventsError(false);
      return;
    }
    let cancelled = false;
    const isNewRun = lastDetailRun.current !== selectedId;
    lastDetailRun.current = selectedId;
    if (isNewRun) {
      detailAfter.current = null;
      detailBefore.current = undefined;
      setDetailEvents([]);
      setDetailEventsHasMore(false);
      setDetailEventsLoading(true);
      setDetailEventsLoadingMore(false);
      setDetailEventsError(false);
    }
    let fetching = false;
    const fetchLatest = async () => {
      if (fetching) return;
      fetching = true;
      try {
        if (detailAfter.current === null) {
          const page = await taskRunEvents(selectedId, undefined, EVENT_PAGE);
          if (cancelled) return;
          detailBefore.current = page.events[0];
          detailAfter.current = page.events.reduce((id, event) => Math.max(id, event.id), 0);
          setDetailEvents(page.events);
          setDetailEventsHasMore(page.hasMore);
        } else {
          do {
            const page = await taskRunEvents(selectedId, undefined, EVENT_PAGE, detailAfter.current);
            if (cancelled) return;
            const last = page.events.at(-1);
            if (!last) break;
            detailAfter.current = last.id;
            setDetailEvents((previous) => mergeEvents(previous, page.events));
            if (!page.hasMore) break;
          } while (true);
        }
        setDetailEventsError(false);
      } catch {
        if (!cancelled) setDetailEventsError(true);
      } finally {
        fetching = false;
        if (!cancelled) setDetailEventsLoading(false);
      }
    };
    void fetchLatest();
    if (!detailActive) {
      return () => {
        cancelled = true;
      };
    }
    const stopPolling = pollWhileVisible(fetchLatest, 5_000, onWindowVisibility);
    return () => {
      cancelled = true;
      stopPolling();
    };
  }, [selectedId, detailActive]);

  const loadEarlierDetailEvents = async (): Promise<boolean> => {
    const oldest = detailBefore.current;
    const runId = selectedId;
    if (!runId || !oldest || detailEventsLoadingMore) return false;
    const scope = detailScope.current;
    const isCurrent = () => selectedIdRef.current === runId && detailScope.current === scope;
    setDetailEventsLoadingMore(true);
    try {
      const page = await taskRunEvents(runId, { at: oldest.at, id: oldest.id }, EVENT_PAGE);
      if (!isCurrent()) return false;
      detailBefore.current = page.events[0] ?? oldest;
      setDetailEvents((previous) => mergeEvents(page.events, previous));
      setDetailEventsHasMore(page.hasMore);
      setDetailEventsError(false);
      return page.events.length > 0;
    } catch {
      if (isCurrent()) setDetailEventsError(true);
      return false;
    } finally {
      if (isCurrent()) setDetailEventsLoadingMore(false);
    }
  };

  const activeRuns = useMemo(
    () =>
      center.running.filter(
        (run) =>
          matches(run) &&
          (run.state === "running" || run.state === "recording" || run.state === "finalizing"),
      ),
    [center.running, matches],
  );
  // 仅对当前可见的任务卡和已打开的详情抽屉批量按需加载录制报告；摘要与详情共用同一份结果。
  const reportTargetRuns = useMemo(() => {
    const list = [...activeRuns];
    if (selected && !list.some((item) => item.id === selected.id)) list.push(selected);
    return list;
  }, [activeRuns, selected]);
  const recordingByRunId = useMemo(() => {
    const map: Record<string, RecordingInfo | null> = {};
    for (const run of reportTargetRuns) map[run.id] = recordingForRun(run, recordings);
    return map;
  }, [reportTargetRuns, recordings]);
  const reportIds = useMemo(
    () => reportTargetRuns.map((run) => reportIdForRun(run, recordingByRunId[run.id])),
    [reportTargetRuns, recordingByRunId],
  );
  const expandReportEventIds = useCallback(
    (changedId: string) => expandTaskReportChangedIds(changedId, reportTargetRuns, recordingByRunId),
    [reportTargetRuns, recordingByRunId],
  );
  const reportsById = useRecordingReports(reportIds, {
    expandChangedIds: expandReportEventIds,
  });
  const queuedRuns = useMemo(
    () => center.running.filter((run) => run.state === "queued" && matches(run)),
    [center.running, matches],
  );
  const historyRuns = useMemo(() => center.history.filter(matches), [center.history, matches]);
  // 历史最多 1000 场，全量 DOM 在低配机器上首次布局开销明显。
  // 表格保持原生语义，用上下 spacer 行撑出滚动高度，只渲染视口附近的行。
  const historyStart = Math.min(
    historyRuns.length,
    Math.max(0, Math.floor(historyScrollTop / HISTORY_ROW) - HISTORY_OVERSCAN),
  );
  const historyEnd = Math.max(
    historyStart,
    Math.min(
      historyRuns.length,
      Math.ceil((historyScrollTop + HISTORY_VIEWPORT) / HISTORY_ROW) + HISTORY_OVERSCAN,
    ),
  );
  const visibleHistory = historyRuns.slice(historyStart, historyEnd);
  const incidents = useMemo(
    () =>
      center.incidents.filter((incident) => {
        if (platformFilter && incident.platform !== platformFilter) return false;
        if (roomFilter && incident.roomId !== roomFilter) return false;
        return true;
      }),
    [center.incidents, platformFilter, roomFilter],
  );
  const autoMergeTodos = useMemo(
    () => allAutoMergeTodos.filter((item) =>
      (!platformFilter || item.platform === platformFilter) &&
      (!roomFilter || item.roomId === roomFilter),
    ),
    [allAutoMergeTodos, platformFilter, roomFilter],
  );
  const queuedCount = queuedRuns.length;
  const runCount = activeRuns.length + queuedCount;
  // 失败 Run 同时出现在「需要处理」和历史里，不能把两张卡算成两条记录。
  // 只有找不到对应 Run 的异常（例如登录失效）才是额外的一条。
  const orphanIncidentCount = useMemo(
    () =>
      incidents.filter((incident) => {
        if (incident.taskId) {
          return !allRuns.some((run) => run.tasks.some((task) => task.id === incident.taskId));
        }
        if (incident.roomId) return !allRuns.some((run) => run.room?.id === incident.roomId);
        return true;
      }).length,
    [allRuns, incidents],
  );

  // 平台/直播间筛选后，顶部统计卡必须跟着筛选走；否则会出现
  // 「列表 0 条，但统计仍显示 1 个房间在录」的自相矛盾。
  const shownSummary = useMemo(() => {
    if (!platformFilter && !roomFilter) return center.summary;
    const health = platformFilter
      ? center.platforms.find((item) => item.platform === platformFilter)
      : undefined;
    const room = roomFilter
      ? allRuns.map((run) => run.room).find((item) => item?.id === roomFilter)
      : undefined;
    const recentFailed = historyRuns.filter((run) => run.failedRecently).length;
    // 直播间筛选可能和平台筛选同时存在（从设置页跳转后又会点平台卡），
    // 此时房间必须同时属于该平台，否则统计会和列表一样归零。
    const roomMatches = !!room && (!platformFilter || room.platform === platformFilter);
    return {
      ...center.summary,
      rooms: roomFilter ? (roomMatches ? 1 : 0) : (health?.rooms ?? 0),
      live: roomFilter ? (roomMatches && room?.isLive ? 1 : 0) : (health?.live ?? 0),
      recording: activeRuns.filter((run) => run.state === "recording").length,
      queued: queuedCount,
      failed: recentFailed,
    };
  }, [
    activeRuns,
    allRuns,
    center.platforms,
    center.summary,
    historyRuns,
    platformFilter,
    queuedCount,
    roomFilter,
  ]);

  const refresh = async () => {
    if ((await load()).ok) notify.success(t("tasks.refreshed"));
  };

  const cancel = async (task: TaskView) => {
    if (!task.sessionId) return;
    setBusyId(task.id);
    try {
      await postCancel(task.sessionId);
      notify.info(t("tasks.cancelRequested"));
      await load();
    } catch (err) {
      notify.error(err);
    } finally {
      setBusyId(null);
    }
  };

  const stopRecording = async (run: RunView) => {
    const roomId = run.room?.id;
    if (!roomId || busyId) return;
    setBusyId(`record:${roomId}`);
    try {
      await recordStop(roomId);
      await load();
    } catch (err) {
      if (!isProxyError(err)) notify.error(err);
    } finally {
      setBusyId(null);
    }
  };

  const retry = async (task: TaskView) => {
    if (!task.sessionId) return;
    // 烧录重试会在后端跑整场 x264 编码，可能持续数分钟。不能一直持有
    // 全局 busyId，否则任务页所有取消/重试按钮会被锁死；后台派发后立即
    // 放开 UI，取消按钮仍能命中 post::TASKS 里的真实任务。
    if (task.kind === "burn") {
      if (burnRetryRef.current.has(task.id)) return;
      burnRetryRef.current.add(task.id);
      notify.info(t("tasks.retryRequested"));
      window.setTimeout(() => {
        if (mountedRef.current) void load();
      }, 250);
      void sessionBurnRetry(task.sessionId)
        .then(() => {
          if (!mountedRef.current) return;
          notify.success(t("tasks.retryBurnDone"));
          return load();
        })
        .catch((err) => {
          if (mountedRef.current) notify.error(err);
        })
        .finally(() => {
          burnRetryRef.current.delete(task.id);
        });
      return;
    }
    setBusyId(task.id);
    try {
      if (task.kind === "finalize") {
        await finalizeRetry(task.sessionId);
        notify.info(t("tasks.retryFinalizeRequested"));
      } else {
        await postRetry(task.sessionId);
        notify.info(t("tasks.retryRequested"));
      }
      await load();
    } catch (err) {
      notify.error(err);
    } finally {
      setBusyId(null);
    }
  };

  const copyDiagnostics = async (run: RunView) => {
    const recording = recordingForRun(run, recordings);
    const reportId = reportIdForRun(run, recording);
    const report = reportId ? reportsById[reportId] : undefined;
    const reportLines = formatRecordingReport(report, taskMessageTranslator(t), {
      detail: true,
      localizeQuality: qualityText,
      localizeLine: lineText,
    }).map((line) => line.text);
    const text = formatRunDiagnostics(run, {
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
    try {
      await navigator.clipboard.writeText(text);
      notify.success(t("tasks.copied"));
    } catch (err) {
      notify.error(err);
    }
  };

  const incidentRun = (incident: Incident): RunView | undefined =>
    incident.taskId
      ? allRuns.find((run) => run.tasks.some((task) => task.id === incident.taskId))
      : incident.roomId
        ? allRuns.find((run) => run.room?.id === incident.roomId)
        : undefined;

  const showRunning = filter === "all" || filter === "running";
  const showQueued = filter === "all" || filter === "queued";
  const showIncidents = filter === "all" || filter === "incidents";
  const showAutoMerge = filter === "all" || filter === "incidents";
  const showHistory = filter === "all";

  return (
    <PageShell>
      <PageToolbar className="pt-4">
        <PageChip active={filter === "all"} onClick={() => setFilter("all")}>
          {t("tasks.filterAll")}
          <span className="tnum ml-1.5 text-caption opacity-60">{runCount + historyRuns.length + orphanIncidentCount + autoMergeTodos.length}</span>
        </PageChip>
        <PageChip active={filter === "running"} onClick={() => setFilter("running")}>
          {t("tasks.filterRunning")}
          <span className="tnum ml-1.5 text-caption opacity-60">{activeRuns.length}</span>
        </PageChip>
        <PageChip active={filter === "queued"} onClick={() => setFilter("queued")}>
          {t("tasks.filterQueued")}
          <span className="tnum ml-1.5 text-caption opacity-60">{queuedCount}</span>
        </PageChip>
        <PageChip active={filter === "incidents"} onClick={() => setFilter("incidents")}>
          {t("tasks.filterIncidents")}
          <span className="tnum ml-1.5 text-caption opacity-60">{incidents.length + autoMergeTodos.length}</span>
        </PageChip>
        {platformFilter ? (
          <PageChip active onClick={() => setPlatformFilter(null)}>
            {platformName(t, platformFilter)}
            <span className="ml-1.5 opacity-60">×</span>
          </PageChip>
        ) : null}
        {roomFilter ? (
          <PageChip active onClick={() => setRoomFilter(null)}>
            {t("tasks.filterRoom")}
            <span className="ml-1.5 opacity-60">×</span>
          </PageChip>
        ) : null}
        <div className="ml-auto flex shrink-0 items-center gap-2">
          <Button size="sm" variant="secondary" onClick={() => setSearchOpen(true)}>
            {t("tasks.eventSearch")}
          </Button>
          <Button size="sm" variant="secondary" onClick={() => void refresh()}>
            {t("tasks.refresh")}
          </Button>
        </div>
      </PageToolbar>

      <PageBody className="pb-8">
        {!loaded ? (
          // 首帧 center 还是 EMPTY_CENTER；先别拿它渲染统计和平台卡，
          // 否则会在真实数据到达前闪一下全 0 的仪表盘，再切到空态。
          <div className="flex flex-1 items-center justify-center" aria-live="polite">
            <span className="sr-only">{t("tasks.loading")}</span>
          </div>
        ) : loadFailed ? (
          <PageEmpty
            className="flex-1"
            title={t("tasks.loadFailedTitle")}
            description={t("tasks.loadFailedBody")}
            icon={<EmptyArt kind="tasks" />}
            action={
              <Button size="sm" variant="secondary" onClick={() => void load()}>
                {t("common.retry")}
              </Button>
            }
          />
        ) : center.summary.rooms === 0 &&
          allRuns.length === 0 &&
          center.incidents.length === 0 &&
          autoMergeTodos.length === 0 ? (
          <PageEmpty
            className="flex-1"
            title={t("tasks.emptyTitle")}
            description={t("tasks.emptyBody")}
            icon={<EmptyArt kind="tasks" />}
            action={
              onOpenMonitor ? (
                <Button size="sm" variant="secondary" onClick={onOpenMonitor}>
                  {t("tasks.emptyAction")}
                </Button>
              ) : undefined
            }
          />
        ) : (
          <>
            <div className="grid grid-cols-2 gap-2 sm:grid-cols-5">
              {[
                { label: t("tasks.summaryRooms"), value: shownSummary.rooms, tone: "text-ink" },
                { label: t("tasks.summaryLive"), value: shownSummary.live, tone: "text-live" },
                { label: t("tasks.summaryRecording"), value: shownSummary.recording, tone: "text-rec" },
                { label: t("tasks.summaryQueued"), value: shownSummary.queued, tone: "text-warn" },
                { label: t("tasks.summaryFailed"), value: shownSummary.failed, tone: shownSummary.failed > 0 ? "text-rec" : "text-ink" },
              ].map((item) => (
                <div key={item.label} className="rounded-panel border border-line bg-surface px-3 py-2.5">
                  <div className="text-meta text-faint">{item.label}</div>
                  <div className={cx("mt-0.5 text-metric font-semibold leading-6 tabular-nums", item.tone)}>{item.value}</div>
                </div>
              ))}
            </div>

            <section className="mt-4">
              <div className="mb-2 flex items-baseline gap-2">
                <h2 className="text-caption font-semibold uppercase tracking-[0.12em] text-faint">{t("tasks.platformTitle")}</h2>
                <span className="text-meta text-faint">{t("tasks.platformHint")}</span>
              </div>
              <div className="grid grid-cols-2 gap-2 lg:grid-cols-4">
                {center.platforms.map((health) => (
                  <PlatformCard
                    key={health.platform}
                    health={health}
                    active={platformFilter === health.platform}
                    onSelect={() => setPlatformFilter((current) => (current === health.platform ? null : health.platform))}
                  />
                ))}
              </div>
              <div className="mt-2 flex min-w-0 items-center gap-3 rounded-panel border border-line bg-surface px-3.5 py-2 text-meta text-muted">
                <span className="shrink-0 font-mono uppercase tracking-[0.12em] text-faint">{t("tasks.systemTitle")}</span>
                <span className="inline-flex shrink-0 items-center gap-1.5">
                  <span className={cx("h-1.5 w-1.5 rounded-full", center.system.ffmpegOk ? "bg-live" : "bg-rec")} />
                  {center.system.ffmpegOk ? t("tasks.systemFfmpegOk") : t("tasks.systemFfmpegMissing")}
                </span>
                <span className="shrink-0 text-faint">·</span>
                <span className={cx("shrink-0", center.system.diskLow && "text-warn")}>
                  {t("tasks.systemDisk")}{" "}
                  {center.system.diskFreeBytes != null ? formatBytes(center.system.diskFreeBytes) : "—"}
                </span>
                {center.system.mediaRoot ? (
                  <span className="min-w-0 flex-1 truncate text-right text-meta text-faint" title={center.system.mediaRoot}>
                    {center.system.mediaRoot}
                  </span>
                ) : null}
              </div>
            </section>

            {showAutoMerge && autoMergeTodos.length > 0 ? (
              <AutoMergeTodos items={autoMergeTodos} onRefresh={refreshAutoMerge} />
            ) : null}

            {showIncidents && incidents.length > 0 ? (
              <section className="mt-5">
                <div className="mb-2 flex items-baseline gap-2">
                  <h2 className="text-body font-semibold text-ink">{t("tasks.incidentsTitle")}</h2>
                  <span className="text-caption tabular-nums text-faint">{incidents.length}</span>
                  <span className="ml-auto text-meta text-faint">{t("tasks.incidentsHint")}</span>
                </div>
                <div className="overflow-hidden rounded-panel border border-line bg-surface">
                  {incidents.map((incident) => (
                    <IncidentRow
                      key={incident.id}
                      incident={incident}
                      run={incidentRun(incident)}
                      busy={busyId != null}
                      onRetry={(task) => void retry(task)}
                      onOpenSettings={(page) => onOpenSettings?.(page)}
                      onOpenRun={(run) => setSelectedId(run.id)}
                      onOpenRoom={(roomId) => onOpenRoom?.(roomId)}
                    />
                  ))}
                </div>
              </section>
            ) : null}

            {showIncidents &&
            filter === "incidents" &&
            incidents.length === 0 &&
            autoMergeTodos.length === 0 ? (
              <section className="mt-5">
                <div className="mb-2 flex items-baseline gap-2">
                  <h2 className="text-body font-semibold text-ink">{t("tasks.incidentsTitle")}</h2>
                  <span className="text-caption tabular-nums text-faint">0</span>
                </div>
                <div className="rounded-panel border border-line bg-surface">
                  <InlineEmpty
                    icon="search"
                    title={t("tasks.emptyIncidents")}
                    description={t("tasks.emptyIncidentsHint")}
                  />
                </div>
              </section>
            ) : null}

            {showRunning ? (
              <section className="mt-5">
                <div className="mb-2 flex items-baseline gap-2">
                  <h2 className="text-body font-semibold text-ink">{t("tasks.running")}</h2>
                  <span className="text-caption tabular-nums text-faint">{activeRuns.length}</span>
                </div>
                {activeRuns.length === 0 ? (
                  <div className="rounded-panel border border-line bg-surface">
                    <InlineEmpty
                      icon="tasks"
                      title={t("tasks.emptyRunning")}
                      description={t("tasks.emptyRunningHint")}
                    />
                  </div>
                ) : (
                  <div className="space-y-2">
                    {activeRuns.map((run) => {
                      const runRecording = recordingForRun(run, recordings);
                      const runReportId = reportIdForRun(run, runRecording);
                      return (
                        <RunCard
                          key={run.id}
                          run={run}
                          recording={runRecording}
                          report={runReportId ? reportsById[runReportId] : undefined}
                          now={center.generatedAt || Math.floor(Date.now() / 1000)}
                          busy={busyId != null}
                          onCancel={(task) => void cancel(task)}
                          onStopRecording={() => void stopRecording(run)}
                          onOpen={() => setSelectedId(run.id)}
                        />
                      );
                    })}
                  </div>
                )}
              </section>
            ) : null}

            {showQueued && (queuedRuns.length > 0 || filter === "queued") ? (
              <section className="mt-5">
                <div className="mb-2 flex items-baseline gap-2">
                  <h2 className="text-body font-semibold text-ink">{t("tasks.queuedTitle")}</h2>
                  <span className="text-caption tabular-nums text-faint">{queuedCount}</span>
                </div>
                {queuedRuns.length === 0 ? (
                  <div className="rounded-panel border border-line bg-surface">
                    <InlineEmpty icon={null} title={t("tasks.emptyQueued")} className="py-4" />
                  </div>
                ) : (
                  <div className="overflow-hidden rounded-panel border border-line bg-surface">
                    {queuedRuns.map((run) => (
                      <QueuedRow
                        key={run.id}
                        run={run}
                        now={center.generatedAt || Math.floor(Date.now() / 1000)}
                        busy={busyId != null}
                        onCancel={(task) => void cancel(task)}
                        onOpen={() => setSelectedId(run.id)}
                      />
                    ))}
                  </div>
                )}
              </section>
            ) : null}

            {showHistory ? (
              <section className="mt-5">
                <div className="mb-2 flex items-baseline gap-2">
                  <h2 className="text-body font-semibold text-ink">{t("tasks.history")}</h2>
                  <span className="text-caption tabular-nums text-faint">{historyRuns.length}</span>
                </div>
                {!loaded ? (
                  <div className="rounded-panel border border-line bg-surface px-5 py-8 text-center text-body text-faint">
                    {t("tasks.loading")}
                  </div>
                ) : historyRuns.length === 0 ? (
                  <div className="rounded-panel border border-line bg-surface">
                    <InlineEmpty
                      icon="tasks"
                      title={t("tasks.emptyHistory")}
                      description={t("tasks.emptyHistoryHint")}
                    />
                  </div>
                ) : (
                  <div className="overflow-hidden rounded-panel border border-line bg-surface">
                    <div
                      ref={historyScrollRef}
                      onScroll={(event) => setHistoryScrollTop(event.currentTarget.scrollTop)}
                      className="max-h-[420px] overflow-auto"
                    >
                    <table className="w-full table-fixed border-collapse">
                      <thead className="sticky top-0 z-10 bg-surface">
                        <tr className="border-b border-line text-left text-meta text-faint">
                          <th className="w-[36%] px-4 py-2 font-medium">{t("tasks.colRoom")}</th>
                          <th className="w-[13%] px-2 py-2 font-medium">{t("tasks.colDuration")}</th>
                          <th className="w-[13%] px-2 py-2 font-medium">{t("tasks.colBytes")}</th>
                          <th className="w-[16%] px-2 py-2 font-medium">{t("tasks.colEnded")}</th>
                          <th className="w-[22%] px-4 py-2 text-right font-medium">{t("tasks.colState")}</th>
                        </tr>
                      </thead>
                      <tbody>
                        {historyStart > 0 ? (
                          <tr aria-hidden="true">
                            <td colSpan={5} style={{ height: historyStart * HISTORY_ROW, padding: 0, border: 0 }} />
                          </tr>
                        ) : null}
                        {visibleHistory.map((run) => {
                          const runSpec = resolveRunMediaSpec(run, null);
                          const runSpecLabel = runSpec ? mediaSpecLabel(runSpec) : null;
                          return (
                          <tr
                            key={run.id}
                            tabIndex={0}
                            onClick={() => setSelectedId(run.id)}
                            onKeyDown={(event) => {
                              if (
                                (event.key !== "Enter" && event.key !== " ") ||
                                event.target !== event.currentTarget
                              )
                                return;
                              event.preventDefault();
                              setSelectedId(run.id);
                            }}
                            className="h-14 cursor-pointer border-b border-line hover:bg-raised/50 focus-visible:bg-raised/60 focus-visible:outline-none"
                          >
                            <td className="min-w-0 px-4 py-1.5">
                              <div className="flex min-w-0 items-center gap-2">
                                <span className="shrink-0 text-meta text-faint">{platformName(t, run.room?.platform)}</span>
                                <span className="min-w-0 flex-1 truncate text-caption text-ink">
                                  {run.room?.hostName || run.room?.title || t("tasks.detailNoRoom")}
                                </span>
                                <MergeKindBadge run={run} />
                              </div>
                              <div className="mt-0.5 flex min-w-0 items-center gap-1.5 text-meta text-faint">
                                {runSpecLabel ? (
                                  <>
                                    <span className="max-w-[56%] shrink-0 truncate text-muted" title={runSpecLabel}>
                                      {runSpecLabel}
                                    </span>
                                    <span aria-hidden>·</span>
                                  </>
                                ) : null}
                                <span className="min-w-0 flex-1 truncate">{run.room?.title ?? "—"}</span>
                              </div>
                            </td>
                            <td className="truncate px-2 py-1.5 text-meta tabular-nums text-muted">{formatDuration(run.durationMs)}</td>
                            <td className="truncate px-2 py-1.5 text-meta tabular-nums text-muted">{formatBytes(run.bytes)}</td>
                            <td className="truncate px-2 py-1.5 text-meta tabular-nums text-faint">{formatTime(run.endedAt ?? run.startedAt)}</td>
                            <td className="px-4 py-1.5 text-right">
                              <div className="flex items-center justify-end gap-1.5">
                                <Chip tone={stateTone(run.state)} dot>
                                  {stateLabel(t, run.state)}
                                </Chip>
                                <button
                                  type="button"
                                  aria-label={`${t("tasks.detailOpen")} ${run.room?.hostName || run.room?.title || run.id}`}
                                  onClick={(event) => {
                                    event.stopPropagation();
                                    setSelectedId(run.id);
                                  }}
                                  className="focus-ring flex h-6 w-6 shrink-0 items-center justify-center rounded-ctl text-strong leading-none text-faint transition-colors hover:bg-raised hover:text-ink"
                                >
                                  <span aria-hidden="true">›</span>
                                </button>
                              </div>
                            </td>
                          </tr>
                          );
                        })}
                        {historyEnd < historyRuns.length ? (
                          <tr aria-hidden="true">
                            <td colSpan={5} style={{ height: (historyRuns.length - historyEnd) * HISTORY_ROW, padding: 0, border: 0 }} />
                          </tr>
                        ) : null}
                      </tbody>
                    </table>
                    </div>
                  </div>
                )}
                {loaded && center.historyHasMore ? (
                  <div className="mt-3 flex justify-center">
                    {historyLimit < HISTORY_MAX ? (
                      <Button size="sm" variant="secondary" disabled={loadingMore} onClick={() => void loadMore()}>
                        {loadingMore ? t("tasks.loadingMore") : t("tasks.loadMore")}
                      </Button>
                    ) : (
                      <span className="text-meta text-faint">{t("tasks.historyMax", { n: HISTORY_MAX })}</span>
                    )}
                  </div>
                ) : null}
              </section>
            ) : null}
          </>
        )}
      </PageBody>

      <EventSearchDialog
        open={searchOpen}
        onOpenChange={setSearchOpen}
        initialPlatform={platformFilter}
        onOpenFiles={onOpenRoomFiles}
      />

      {selected ? (() => {
        const selectedRecording = recordingForRun(selected, recordings);
        const selectedReportId = reportIdForRun(selected, selectedRecording);
        return (
          <DetailDrawer
            run={selected}
            recording={selectedRecording}
            report={selectedReportId ? reportsById[selectedReportId] : undefined}
            events={detailEvents}
            eventsHasMore={detailEventsHasMore}
            eventsLoading={detailEventsLoading}
            eventsLoadingMore={detailEventsLoadingMore}
            eventsError={detailEventsError}
            onLoadEarlier={loadEarlierDetailEvents}
            busy={busyId != null}
            canOpenFiles={!!selected.room && !!onOpenRoomFiles}
            onClose={() => setSelectedId(null)}
            onCancel={(task) => void cancel(task)}
            onRetry={(task) => void retry(task)}
            onStopRecording={() => void stopRecording(selected)}
            onOpenFiles={() => {
              if (selected.room && onOpenRoomFiles) onOpenRoomFiles(selected.room.id);
            }}
            onCopy={() => void copyDiagnostics(selected)}
          />
        );
      })() : null}
    </PageShell>
  );
}
