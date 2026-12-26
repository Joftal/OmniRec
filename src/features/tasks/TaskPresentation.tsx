import type { TFunction } from "i18next";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Chip, cx } from "../../components/ui/Controls";
import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";
import type { RunRoom } from "../../lib/bindings/RunRoom";
import type { RunView } from "../../lib/bindings/RunView";
import type { TaskView } from "../../lib/bindings/TaskView";
import { clockMs, recordedClock } from "../recording/recordingTime";
import { STATUS_TEXT } from "../recording/RecordingStatus";
import { formatActualLineLabel } from "../monitor/roomMediaSpec";
import {
  formatRestore,
  parseRestoreInfo,
} from "../monitor/restoreState";
import { usableQualityName } from "../monitor/streamChoiceText";
import { usePlatformImage } from "../../lib/platformImage";
import { lineText, qualityPendingText, qualityText } from "../../lib/platformText";
import { mediaSpecLabel } from "../recording/mediaSpec";
import { recordingSpecLines, stripQualityMediaSuffix, type MediaSpecInput } from "../recording/mediaSpecCore";
import { runStatus, stateLabel } from "./runStatus";
import { stagesWithExports } from "./stageTimeline";
import {
  formatTaskMessage,
  localizeTaskMessage,
  type TaskMessageTranslate,
} from "./taskEventText";
import {
  TASK_KIND_KEYS,
  formatTaskDetailText,
  mergeRunKind,
  taskKindKey,
  taskKindLabel,
  type TaskDetailContext,
} from "./mergePresentation";
import {
  ACTIVE_RUN_STATES as SHARED_ACTIVE_RUN_STATES,
  currentAutoPost,
  isCancelableTask,
  retryableFailedFinalizeTask,
  retryableFailedTask,
} from "./taskDetail.ts";

export { taskKindKey, taskKindLabel };

export const ACTIVE_RUN_STATES = SHARED_ACTIVE_RUN_STATES;

export const STAGE_KEYS: Record<string, string> = {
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

export const KIND_KEYS: Record<string, string> = TASK_KIND_KEYS;

export function formatDuration(ms: number): string {
  return ms > 0 ? recordedClock(ms) : "—";
}

export function formatClock(seconds: number): string {
  if (!seconds) return "—";
  const date = new Date(seconds * 1000);
  if (Number.isNaN(date.getTime())) return "—";
  return date.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit", second: "2-digit" });
}

export function formatBytes(bytes: number): string {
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

export function formatElapsed(seconds: number): string {
  return clockMs(seconds * 1000);
}

export function recordingQualityName(recording: RecordingInfo, target: boolean): string {
  const raw = target ? recording.targetQuality : recording.quality;
  const cleaned = stripQualityMediaSuffix(raw);
  const label = usableQualityName(cleaned);
  return (label ? qualityText(label) || label : "") || qualityPendingText();
}

export function taskRestoreCopy(t: TFunction, recording: RecordingInfo | null | undefined) {
  const info = parseRestoreInfo(recording);
  if (!info || !recording) return null;
  return formatRestore(
    info,
    {
      target: recordingQualityName(recording, true),
      actual: recordingQualityName(recording, false),
      line: formatActualLineLabel(recording.line, t, lineText),
    },
    (key, params) => (params ? t(key, params) : t(key)),
  );
}

export function stageLabel(t: (key: string) => string, stage: string | null | undefined): string {
  if (!stage) return "—";
  return t(STAGE_KEYS[stage] ?? "tasks.stageUnknown");
}

export function taskMessageTranslator(t: TFunction): TaskMessageTranslate {
  return (key, params) => (params ? t(key, params) : t(key));
}

export function localizedTaskText(
  t: TFunction,
  language: string | undefined,
  message: string | null | undefined,
): string | null {
  return localizeTaskMessage(message, taskMessageTranslator(t), language);
}

export function localizedTaskDetail(
  context: TaskDetailContext | null | undefined,
  t: TFunction,
  language: string | undefined,
): string | null {
  return formatTaskDetailText(context, taskMessageTranslator(t), {
    lang: language,
    localizeQuality: qualityText,
  });
}

/** 任务 detail 的统一展示：优先本地化结构化模式/规格，其余保留原有消息本地化。 */
export function taskDetailLabel(
  t: TFunction,
  language: string | undefined,
  task: Pick<TaskView, "kind" | "stage" | "detail"> | null | undefined,
): string | null {
  const raw = typeof task?.detail === "string" ? task.detail : null;
  if (!raw) return null;
  const structured = localizedTaskDetail(task, t, language);
  if (structured && structured !== raw.trim()) return structured;
  return localizedTaskText(t, language, raw);
}

/// 任务事件消息统一走纯文本渲染：291 修复结果按语言重排并拆出位置行，旧消息原样显示。
export function TaskMessage({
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
  if (display.lines.length === 1) {
    return <span className={cx("wrap-anywhere", className)}>{display.lines[0]}</span>;
  }
  return (
    <span className={cx("wrap-anywhere", className)}>
      {display.lines.map((line, index) => (
        <span key={index} className={cx("block wrap-anywhere", index > 0 && "mt-0.5")}>
          {line}
        </span>
      ))}
    </span>
  );
}

export function MergeKindBadge({ run }: { run: RunView }) {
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

export function TaskSpec({ spec, compact = false }: { spec: MediaSpecInput | null; compact?: boolean }) {
  const { t, i18n } = useTranslation();
  if (!spec) return <span className="text-caption text-faint">—</span>;
  const label = mediaSpecLabel(spec);
  const lines = spec.mediaKind === "merge" || spec.specsMixed
    ? null
    : recordingSpecLines(spec, key => t(key), { localizeQuality: qualityText });
  const english = i18n.resolvedLanguage === "en-US";
  const quality = lines?.quality ?? label;
  return (
    <span className="flex min-w-0 flex-col gap-0.5 leading-4" title={label}>
      <span className={cx(
        "text-ink-soft",
        compact ? "truncate" : "wrap-anywhere",
        english || compact ? "text-caption" : "text-body",
      )}>
        {english && compact ? quality.replace(t("watch.qualityText.highFrameRate"), "HFR") : quality}
      </span>
      {lines ? <span className="tnum text-caption text-muted">{lines.resolution}</span> : null}
    </span>
  );
}

export function platformName(t: (key: string) => string, platform: string | null | undefined): string {
  const raw = typeof platform === "string" ? platform.trim() : "";
  if (!raw) return "—";
  const key = "platformName." + raw;
  try {
    const translated = t(key);
    if (translated && translated !== key) return translated;
  } catch {
    // 未知平台没有文案时回退原始标识，不显示内部 key 或伪造名称。
  }
  return raw;
}

export function activeTask(run: RunView): TaskView | undefined {
  return run.tasks.find((task) => task.state === "running");
}

export function queuedTasks(run: RunView): TaskView[] {
  return run.tasks.filter((task) => task.state === "queued");
}

export function queuedTask(run: RunView): TaskView | undefined {
  return queuedTasks(run)[0];
}

export function progressOf(run: RunView): number | null {
  const values = run.tasks
    .filter((task) => task.state === "running")
    .map((task) => Math.round(Number(task.percent)))
    .filter((value) => Number.isFinite(value) && value > 0);
  if (values.length === 0) return null;
  return Math.max(0, Math.min(100, Math.max(...values)));
}

export function canCancel(run: RunView): TaskView | undefined {
  const task = currentAutoPost(run)?.task;
  if (task) return isCancelableTask(task) ? task : undefined;
  return run.tasks.find((task) => isCancelableTask(task));
}

export function failedTask(run: RunView): TaskView | undefined {
  return retryableFailedTask(run);
}

/// 收尾失败可能已经重试过：先找最新一条收尾任务，只有它仍失败才允许重试。
export function failedFinalizeTask(run: RunView): TaskView | undefined {
  return retryableFailedFinalizeTask(run);
}

export function clipText(t: TFunction, task: TaskView): string | null {
  if (!task.clipIndex || task.clipCount <= 1) return null;
  return t("tasks.clipOf", { index: task.clipIndex, count: task.clipCount });
}

export function clipOrdinal(t: TFunction, task: TaskView): string | null {
  const index = task.clipIndex;
  return index != null && Number.isSafeInteger(index) && index > 0
    ? t("tasks.detailClipItem", { index })
    : null;
}

export function Avatar({ room }: { room: RunRoom | null }) {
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

type CurrentStatus = ReturnType<typeof runStatus>;

function stageToneClass(state: string, activeClass: string): string {
  switch (state) {
    case "done":
      return "text-live";
    case "active":
      return activeClass;
    case "failed":
      return "text-rec";
    case "partial":
      return "text-warn";
    case "cancelled":
    case "interrupted":
      return "text-warn";
    default:
      return "text-faint";
  }
}

/** 阶段轨道：用明确的阶段名 + 状态文字配合主题语义色，不再使用装饰圆点或占位符号。
 *  待执行阶段只显示阶段名（完整状态保留给读屏和悬停）；录制中直接用当前状态文字，
 *  避免“录制 录制中”这类重复标签。长英文或窄抽屉下按项换行，不把相邻阶段挤出容器。 */
export function StageRail({ run, status }: { run: RunView; status: CurrentStatus }) {
  const { t } = useTranslation();
  const stages = stagesWithExports(run);
  return (
    <ol
      className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1.5"
      aria-label={t("taskDetail.stageRailLabel")}
    >
      {stages.map((stage, index) => {
        const activeClass = stage.key === "record" ? STATUS_TEXT[status.tone] : "text-accent-text";
        const pending = stage.state === "pending";
        const activeRecord = stage.state === "active" && stage.key === "record";
        const stageText = stageLabel(t, stage.key);
        const stateText = activeRecord ? status.label : stateLabel(t, stage.state);
        const stateTone = stageToneClass(stage.state, activeClass);
        const primary = activeRecord ? status.label : stageText;
        const primaryTone = pending
          ? "text-faint"
          : stage.state === "done"
            ? "text-ink-soft"
            : stateTone;
        const showState = !pending && !activeRecord;
        return (
          <li
            key={stage.key}
            className="flex min-w-0 max-w-full items-center gap-1.5"
            title={`${stageText} · ${stateText}`}
          >
            {index > 0 ? (
              <span
                aria-hidden
                className={cx(
                  "h-px w-3 shrink-0",
                  stages[index - 1]?.state === "done" ? "bg-live/35" : "bg-line",
                )}
              />
            ) : null}
            <span className="inline-flex min-w-0 max-w-full flex-wrap items-baseline gap-x-1">
              <span
                className={cx(
                  "min-w-0 wrap-anywhere text-caption",
                  primaryTone,
                  stage.state === "active" && "font-medium",
                )}
              >
                {primary}
              </span>
              {showState ? (
                <span className={cx("min-w-0 wrap-anywhere text-meta", stateTone)}>
                  {stateText}
                </span>
              ) : null}
              {pending ? <span className="sr-only">{stateText}</span> : null}
            </span>
          </li>
        );
      })}
    </ol>
  );
}
