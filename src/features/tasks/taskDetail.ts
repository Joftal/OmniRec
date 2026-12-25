import type { RunView } from "../../lib/bindings/RunView";
import type { TaskEvent } from "../../lib/bindings/TaskEvent";
import type { TaskView } from "../../lib/bindings/TaskView";

export const TASK_DETAIL_TABS = ["overview", "timeline", "segments", "diagnostics"] as const;

export type TaskDetailTab = (typeof TASK_DETAIL_TABS)[number];

/** 删除部分片段后序号不会重排。规格的分母与任务一致，已登记的段数另按 clips.length 展示。 */
export function detailClipDenominator(run: Pick<RunView, "clips" | "tasks">): number {
  const clips = Array.isArray(run.clips) ? run.clips : [];
  const highest = clips.reduce((count, clip) => Math.max(count, clip.clipIndex), clips.length);
  return run.tasks.reduce((count, task) => Math.max(count, task.clipCount ?? 0), highest);
}

/// 老数据或事件写入失败时，至少用任务结果补一条可读时间线。
/// 事件存在时永远优先真实事件，不用结果摘要覆盖更细的阶段信息。
export function resultTimeline(run: RunView): TaskEvent[] {
  return run.tasks
    .map((task, index) => ({
      id: -(index + 1),
      taskId: task.id,
      runId: run.id,
      kind: task.kind,
      // 阶段缺失时保持空值，由展示层明确显示 —，不拿状态冒充阶段。
      stage: task.stage || "",
      state: task.state,
      percent: task.percent,
      message: task.message || task.detail || null,
      at: task.finishedAt ?? task.startedAt,
    }))
    .sort((a, b) => a.at - b.at || a.id - b.id);
}

/// Run id 的前缀是内部键：session:/task:/starting:。详情里不要把技术前缀直接当「场次」。
export function detailRunRef(
  run: Pick<RunView, "id">,
  t: (key: string) => string,
): { label: string; value: string } {
  if (run.id.startsWith("session:")) {
    return { label: t("tasks.detailSession"), value: run.id.slice("session:".length) };
  }
  if (run.id.startsWith("task:")) {
    return { label: t("tasks.detailTask"), value: run.id.slice("task:".length) };
  }
  if (run.id.startsWith("starting:")) {
    return { label: t("tasks.detailStarting"), value: run.id.slice("starting:".length) };
  }
  return { label: t("tasks.detailStarting"), value: run.id };
}

/// 事件检索的平台筛选只来自真实平台列表；保持稳定顺序与去重，不把过期初始平台加入选项。
export function mergePlatformOptions(platformIds: readonly string[]): Array<string | null> {
  const options: Array<string | null> = [null];
  const seen = new Set<string>();
  for (const raw of platformIds) {
    const id = typeof raw === "string" ? raw.trim() : "";
    if (!id || seen.has(id)) continue;
    seen.add(id);
    options.push(id);
  }
  return options;
}

/** 当前选择仅当其仍在真实平台列表内才有效；过期或未知选择返回 null（全部平台）。 */
export function acceptedPlatform(
  platform: string | null | undefined,
  platformIds: readonly string[],
): string | null {
  const raw = typeof platform === "string" ? platform.trim() : "";
  if (!raw) return null;
  return platformIds.some((id) => typeof id === "string" && id.trim() === raw) ? raw : null;
}

/** 仅返回明确的正进度；缺失、0、非有限值都视为未知而不显示 0%。 */
export function knownProgressPercent(value: number | null | undefined): number | null {
  if (typeof value !== "number" || !Number.isFinite(value) || value <= 0) return null;
  const rounded = Math.round(value);
  if (rounded <= 0) return null;
  return Math.min(100, rounded);
}

function isAutoPost(task: TaskView): boolean {
  return task.queue === "auto" && (task.kind === "post" || task.kind === "remux");
}

/** 停录后收尾作业仍在等分段后处理。片号、进度和取消目标都取同一个在途作业。 */
export function currentAutoPost(run: Pick<RunView, "state" | "mediaKind" | "tasks">) {
  if (
    run.mediaKind !== "recording" ||
    (run.state !== "running" && run.state !== "queued" && run.state !== "finalizing")
  ) {
    return null;
  }
  const state = run.state === "queued" ? "queued" : "running";
  const task = run.tasks.find((item) => item.state === state && isAutoPost(item));
  if (!task) return null;
  const stage = task.stage && task.stage !== "running" ? task.stage : "postprocessing";
  return {
    task,
    stage: state === "queued" ? "queued" : stage,
    percent: knownProgressPercent(task.percent),
  };
}

/** 自动分段逐片创建作业，片号上限和首段占位行都不能证明最终片数。 */
export function clipRegistrationPending(
  run: Pick<RunView, "state" | "mediaKind" | "tasks" | "clips">,
): boolean {
  if (run.mediaKind !== "recording" || run.state === "recording") return false;
  if (run.state === "finalizing") {
    return run.clips.some((clip) => clip.status === "recording") || run.tasks.some(isAutoPost);
  }
  return currentAutoPost(run) != null;
}

/** 仅返回真实存在的入队时间；缺失时不得回退到任务开始时间。 */
export function validQueuedAt(value: number | null | undefined): number | null {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : null;
}

export type DetailTimelineSource = "events" | "resultSummary" | "empty";

/** 录制进行中却缺少匹配的实时快照时，详情需明示可能过期，不能静默显示为正常实时数据。 */
export function isRecordingSnapshotMissing(input: {
  runState: string;
  runStage: string;
  hasRecording: boolean;
}): boolean {
  return input.runState === "recording" && input.runStage !== "starting" && !input.hasRecording;
}

/** 时间线来源：真实事件优先，仅已结束且缺失事件记录时回退为任务结果摘要。 */
export function detailTimelineSource(input: {
  activeRun: boolean;
  eventsCount: number;
  loading: boolean;
  error: boolean;
  summaryCount: number;
}): DetailTimelineSource {
  if (input.eventsCount > 0) return "events";
  if (input.loading || input.error) return "empty";
  if (!input.activeRun && input.summaryCount > 0) return "resultSummary";
  return "empty";
}

/** 插入更早事件后，用锚点行原偏移与新偏移重算滚动位置，保持视口不被顶走。 */
export function restoredTimelineScrollTop(
  anchor: { top: number; offset: number },
  currentOffset: number,
): number {
  return anchor.top + (currentOffset - anchor.offset);
}

/** 将命中行放到时间线视口中部，同时限制在可滚动范围内。 */
export function centeredTimelineScrollTop(input: {
  viewportHeight: number;
  rowTop: number;
  rowHeight: number;
  scrollHeight: number;
}): number {
  const max = Math.max(0, input.scrollHeight - input.viewportHeight);
  const centered = input.rowTop - (input.viewportHeight - input.rowHeight) / 2;
  return Math.max(0, Math.min(max, Math.round(centered)));
}

/** 回到最新一页后把时间线定位到最底部（最新事件），不留负值或越界偏移。 */
export function latestTimelineScrollTop(scrollHeight: number, viewportHeight: number): number {
  return Math.max(0, Math.round(Math.max(0, scrollHeight) - Math.max(0, viewportHeight)));
}

export type InitialEventHint = "loadEarlier" | "notFound" | null;

/** 录制、排队、收尾或后处理中的活动 Run：任务页、详情与重试入口共用这一份状态集合。 */
export const ACTIVE_RUN_STATES = new Set(["recording", "running", "finalizing", "queued"]);

/** 当前场次正在录制、排队、收尾或后处理时，旧失败任务不提供重复重试入口。 */
export function runBlocksTaskRetry(run: Pick<RunView, "state">): boolean {
  return ACTIVE_RUN_STATES.has(run.state);
}

/** 任务行/详情/确认框共享的取消能力集合：运行或排队中仅这些类型可取消。 */
export const CANCELABLE_TASK_KINDS = new Set(["post", "remux", "burn", "merge"]);

export function isCancelableTask(
  task: Pick<TaskView, "state" | "kind" | "sessionId"> | null | undefined,
): task is Pick<TaskView, "state" | "kind" | "sessionId"> & { sessionId: string } {
  return (
    !!task &&
    !!task.sessionId &&
    (task.state === "running" || task.state === "queued") &&
    CANCELABLE_TASK_KINDS.has(task.kind)
  );
}

export function cancelModeOf(
  task: Pick<TaskView, "state" | "kind" | "sessionId"> | null | undefined,
): "queue" | "post" | null {
  if (!isCancelableTask(task)) return null;
  return task.state === "queued" ? "queue" : "post";
}

function latestFinalizeTask(run: Pick<RunView, "tasks">): TaskView | undefined {
  return run.tasks
    .filter((item) => item.kind === "finalize" && !!item.sessionId)
    .sort((a, b) => a.startedAt - b.startedAt)
    .at(-1);
}

/** 真实失败或上次退出打断可重试；用户取消的任务（cancelled）不是失败，不提供重试。 */
export function isRetryableFailureState(state: string): boolean {
  return state === "failed" || state === "interrupted";
}

/** 后端为旧数据可能暂缺 postRetryEligible；仅做可选结构扩展，不另建 IPC 类型。 */
type RetryTaskView = Pick<TaskView, "id" | "state" | "kind" | "sessionId" | "clipIndex" | "clipCount"> & {
  postRetryEligible?: boolean | null;
};

/** 会话和组内片号必须指向同一条记录。缺片不能用数组位置补齐，单片保留无片号布局。 */
function matchesPostClip(run: Pick<RunView, "clips">, task: RetryTaskView): boolean {
  const clips = run.clips;
  if (!clips) return true; // 旧快照没有逐片规格。
  if (clips.length === 0) return task.clipCount <= 1;
  const targets = clips.filter((clip) => clip.sessionId === task.sessionId);
  const target = targets[0];
  if (targets.length !== 1 || !target || target.active || target.status === "recording") return false;
  const count = clips.reduce((max, clip) => Math.max(max, clip.clipIndex), clips.length);
  if (count === 1 && task.clipCount <= 1 && task.clipIndex == null) return true;
  return (
    task.clipCount === count &&
    task.clipIndex === target.clipIndex &&
    clips.filter((clip) => clip.clipIndex === task.clipIndex).length === 1
  );
}

/**
 * 列表、详情与确认框共用同一重试资格：
 * - 活动 Run 隐藏旧失败入口；
 * - 只接受真实失败/中断与可重试任务类型，merge 不走 postRetry；
 * - 最新收尾失败需后端确认 finalizeRetryReady；
 * - post/remux 严格遵守后端按精确 session 给出的 postRetryEligible；
 *   字段缺失时兼容旧数据沿用全组保留源文件（run.bytes > 0）规则。
 */
export function retryableTaskAllowed(
  run: Pick<RunView, "state" | "bytes" | "finalizeRetryReady" | "tasks" | "clips">,
  task: RetryTaskView,
): boolean {
  if (runBlocksTaskRetry(run)) return false;
  if (!task.sessionId) return false;
  if (!isRetryableFailureState(task.state)) return false;
  if (task.kind === "finalize") {
    return run.finalizeRetryReady && latestFinalizeTask(run)?.id === task.id;
  }
  if (task.kind === "burn") return true;
  if (task.kind === "post" || task.kind === "remux") {
    if (task.postRetryEligible === false || !matchesPostClip(run, task)) return false;
    if (task.postRetryEligible === true) return true;
    return run.bytes > 0;
  }
  return false;
}

/** 所有可单独重试的失败任务（按列表原始片段/任务顺序），供多失败详情逐项展示。 */
export function retryableFailedTasks(run: RunView): TaskView[] {
  if (runBlocksTaskRetry(run)) return [];
  return run.tasks.filter((task) => retryableTaskAllowed(run, task));
}

/** 可重试的失败任务：活动态 Run 隐藏旧失败入口，非活动失败/部分成功保留原有规则。 */
export function retryableFailedTask(run: RunView): TaskView | undefined {
  if (runBlocksTaskRetry(run)) return undefined;
  return run.tasks.find(
    (task) =>
      task.kind !== "finalize" &&
      isRetryableFailureState(task.state) &&
      retryableTaskAllowed(run, task),
  );
}

/** 收尾失败可能已重试过：只认最新一条收尾失败；活动态 Run 不提供重复重试入口。 */
export function retryableFailedFinalizeTask(run: RunView): TaskView | undefined {
  if (runBlocksTaskRetry(run) || !run.finalizeRetryReady) return undefined;
  const latest = latestFinalizeTask(run);
  return latest && retryableTaskAllowed(run, latest) ? latest : undefined;
}

export type TaskRetryCommandKind = "post" | "burn" | "finalize";

/** 任务详情/列表与 IPC 分发共用的命令分类；merge 没有 postRetry 路径。 */
export function retryActionKindOf(task: Pick<TaskView, "kind">): TaskRetryCommandKind | null {
  if (task.kind === "finalize") return "finalize";
  if (task.kind === "burn") return "burn";
  if (task.kind === "post" || task.kind === "remux") return "post";
  return null;
}

export function retryActionLabelKey(task: Pick<TaskView, "kind">): string {
  if (task.kind === "finalize") return "tasks.retryFinalize";
  if (task.kind === "burn") return "tasks.retryBurn";
  return "tasks.retry";
}

/** 目标事件不在当前页时只给明确提示，不自动请求更早记录；已成功定位后窗口换出不再误报。 */
export function initialEventHint(input: {
  initialEventId: number | null | undefined;
  eventIds: ReadonlyArray<number>;
  loading: boolean;
  error: boolean;
  loadingMore: boolean;
  hasMore: boolean;
  fallbackEvents: boolean;
  alreadyLocated?: boolean;
}): InitialEventHint {
  if (input.initialEventId == null || input.alreadyLocated) return null;
  if (input.loading || input.error || input.loadingMore || input.fallbackEvents) return null;
  if (input.eventIds.includes(input.initialEventId)) return null;
  return input.hasMore ? "loadEarlier" : "notFound";
}

export type DetailFileLocation = {
  path: string;
  source: "recording" | "commit";
  /** 多段录制的 commit 阶段只提供代表片段文件，不能暗示包含全部分段。 */
  representative: boolean;
};

const COMMITTED_STAGE_STATES = new Set(["done", "partial"]);

/**
 * 仅接受明确的绝对文件路径，拒绝错误/说明文案、URL、相对路径和多行文本。
 * 保留真实路径中的空格、Unicode 及常见临时后缀（如 recovery-source.ts）。
 */
export function detailFilePathValue(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const path = value.trim();
  if (!path || path.length > 32767 || /[\u0000-\u001f\u007f]/.test(path)) return null;
  const absolute =
    (path.startsWith("/") && !path.startsWith("//")) ||
    /^[A-Za-z]:[\\/]/.test(path) ||
    /^\\\\[^\\/]+[\\/][^\\/]+/.test(path) ||
    /^\\\\[?.]\\[A-Za-z]:\\/.test(path);
  if (!absolute) return null;
  const basename = path.split(/[\\/]/).filter(Boolean).at(-1) ?? "";
  if (!basename || basename === "." || basename === "..") return null;
  if (!/\.[A-Za-z0-9]{1,8}$/.test(basename)) return null;
  return path;
}

/**
 * 概览文件路径：录制中只认对应实时快照；实时快照缺失或已停止后，
 * 已确认入库（done/partial）的 commit 阶段可提供历史文件路径。
 */
export function detailFilePath(input: {
  recording?: { filePath?: string | null } | null;
  stages?: ReadonlyArray<{ key?: string | null; state?: string | null; detail?: string | null }> | null;
  clipCount?: number | null;
}): DetailFileLocation | null {
  if (input.recording != null) {
    const path = detailFilePathValue(input.recording.filePath);
    return path ? { path, source: "recording", representative: false } : null;
  }
  const commit = input.stages?.find((stage) => stage.key === "commit");
  if (!commit || !commit.state || !COMMITTED_STAGE_STATES.has(commit.state)) return null;
  const path = detailFilePathValue(commit.detail);
  if (!path) return null;
  const clipCount =
    typeof input.clipCount === "number" && Number.isFinite(input.clipCount)
      ? Math.max(0, Math.floor(input.clipCount))
      : 0;
  return { path, source: "commit", representative: clipCount > 1 };
}

/** 事件检索状态机：同一时刻只对应一种可见状态，避免错误/加载文案在多个区域重复出现。 */
export type EventSearchPhase = "loading" | "error" | "empty" | "results";

function validDetailTime(value: number | null | undefined): number | null {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : null;
}

export type DetailPrimaryTime = {
  kind: "recordingStart" | "ended" | "started" | "none";
  labelKey: string;
  value: number | null;
};

/**
 * 详情顶部时间桶：传入实时录制快照时优先开录时间；活动场次（含收尾、后处理、排队）
 * 即使带着旧 endedAt（来自已完成子任务/片段）也只显示开始时间；只有真正已结束的历史
 * 场次才优先显示结束时间。启动阶段或时间缺失时保持空值，不用其它时间冒充。
 */
export function detailPrimaryTime(input: {
  runStage: string | null | undefined;
  runStartedAt: number | null | undefined;
  runEndedAt: number | null | undefined;
  recordingStartedAt?: number | null | undefined;
  /** run.state 属于 ACTIVE_RUN_STATES 时为 true；活动场次的旧 endedAt 不是整场结束。 */
  active?: boolean;
}): DetailPrimaryTime {
  if ((input.runStage ?? "").trim() === "starting") {
    return { kind: "none", labelKey: "tasks.detailStarted", value: null };
  }
  const recordingStart = validDetailTime(input.recordingStartedAt);
  if (recordingStart != null) {
    return { kind: "recordingStart", labelKey: "monitor.timeRecordingStart", value: recordingStart };
  }
  if (!input.active) {
    const ended = validDetailTime(input.runEndedAt);
    if (ended != null) return { kind: "ended", labelKey: "tasks.detailEnded", value: ended };
  }
  const started = validDetailTime(input.runStartedAt);
  if (started != null) return { kind: "started", labelKey: "tasks.detailStarted", value: started };
  return { kind: "none", labelKey: "tasks.detailStarted", value: null };
}

/**
 * 上下文里的开始时间只在能补充顶部时间桶时显示：
 * 顶部已显示同一开始时间（或与开录时间相同）时不再重复一行。
 */
export function detailContextStart(input: {
  runStage?: string | null;
  primaryKind: DetailPrimaryTime["kind"];
  primaryValue: number | null;
  runStartedAt: number | null | undefined;
}): { labelKey: string; value: number } | null {
  if ((input.runStage ?? "").trim() === "starting") return null;
  const started = validDetailTime(input.runStartedAt);
  if (started == null) return null;
  if (input.primaryKind === "started") return null;
  if (input.primaryKind === "recordingStart" && input.primaryValue === started) return null;
  return {
    labelKey: input.primaryKind === "ended" ? "tasks.detailStarted" : "taskDetail.taskStarted",
    value: started,
  };
}

/** 仅采信后端确认的 qualityState；未知或缺失值不据此推断降档/替代线路。 */
export function qualityStateNoticeKey(
  qualityState: string | null | undefined,
  waiting: boolean,
): string | null {
  if (qualityState === "lower" || qualityState === "higher" || qualityState === "deferred") {
    // 等待网络/修复/重连时“正在录制”会与等待状态冲突，等待优先。
    return waiting ? null : `monitor.qualityState.${qualityState}`;
  }
  if (qualityState === "alternate") return "monitor.qualityState.alternate";
  return null;
}

/**
 * 实时录制字段（目标画质/线路/编码/源流）的缺失说明：无实时快照时压缩为一句。
 * 录制中/启动阶段为待确认，排队、后处理、收尾与历史场次明确未记录。
 */
export function recordingFieldsMissingKey(input: {
  runState?: string | null;
  runStage?: string | null;
}): string {
  const state = (input.runState ?? "").trim();
  const stage = (input.runStage ?? "").trim();
  return state === "recording" || stage === "starting"
    ? "taskDetail.recordingFieldsPending"
    : "taskDetail.recordingFieldsMissing";
}

export function eventSearchPhase(input: {
  loading: boolean;
  failed: boolean;
  result: { hits: ReadonlyArray<unknown> } | null;
}): EventSearchPhase {
  if (input.loading) return "loading";
  if (input.failed) return "error";
  if (!input.result) return "loading";
  return input.result.hits.length === 0 ? "empty" : "results";
}

/** 单调请求序号：新请求或取消都会让旧响应失效，可独立测试过期响应保护。 */
export type RequestGuard = {
  next: () => number;
  cancel: () => void;
  current: () => number;
  isCurrent: (id: number) => boolean;
};

export function createRequestGuard(): RequestGuard {
  let seq = 0;
  return {
    next: () => ++seq,
    cancel: () => {
      seq += 1;
    },
    current: () => seq,
    isCurrent: (id) => id === seq,
  };
}

export type EventSearchExportResult = { total: number; written: number };

export type EventSearchExportOptions = {
  lock: { current: boolean };
  isCurrent: () => boolean;
  save: () => Promise<string | null>;
  exportEvents: (path: string) => Promise<EventSearchExportResult>;
  setExporting: (exporting: boolean) => void;
  onExported: (result: EventSearchExportResult) => void;
  onError: (error: unknown) => void;
};

/** CSV 导出保护：防重入、取消另存/条件过期时不写文件也不报成功，并始终释放锁。 */
export async function runEventSearchExport(run: EventSearchExportOptions): Promise<void> {
  if (run.lock.current) return;
  run.lock.current = true;
  run.setExporting(true);
  try {
    const path = await run.save();
    if (typeof path !== "string" || !path || !run.isCurrent()) return;
    const exported = await run.exportEvents(path);
    run.onExported(exported);
  } catch (error) {
    run.onError(error);
  } finally {
    run.lock.current = false;
    run.setExporting(false);
  }
}
