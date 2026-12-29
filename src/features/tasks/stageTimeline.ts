import type { RunView } from "../../lib/bindings/RunView";
import type { TaskEvent } from "../../lib/bindings/TaskEvent";
import type { TaskView } from "../../lib/bindings/TaskView";
import { dateTimeParts } from "../recording/recordingTime.ts";

const STEP_LABELS = {
  preparing: "taskDetail.stepPrepare",
  converting: "taskDetail.stepConvert",
  validating: "taskDetail.stepValidate",
  committing: "tasks.stageCommit",
  checking_media: "tasks.stageCheckingMedia",
  internal_repair: "tasks.stageInternalRepair",
  splitting: "tasks.stageSplitting",
  merging: "tasks.stageMerging",
  fallback: "tasks.stageFallback",
};

function stageKey(kind: string) {
  switch (kind) {
    case "remux": return "post";
    case "merge": return "merging";
    case "danmaku": return "exporting";
    default: return kind;
  }
}

function isSessionNotice(event: TaskEvent) {
  return event.taskId.startsWith("finalize:notice:") || event.taskId.startsWith("record:notice:");
}

function running(state: string) {
  return ["active", "running", "recording", "finalizing", "queued"].includes(state);
}

function failed(state: string) {
  return state === "failed" || state === "interrupted";
}

function valid(at: number | null | undefined): at is number {
  return at != null && Number.isFinite(at) && at > 0;
}

function first(times: (number | null | undefined)[]) {
  const values = times.filter(valid);
  return values.length ? Math.min(...values) : null;
}

function last(times: (number | null | undefined)[]) {
  const values = times.filter(valid);
  return values.length ? Math.max(...values) : null;
}

// 只有失败结果、没有任务历史时，后端用场次时间构造重试入口，不能当作实际处理时间。
function hasTaskClock(task: TaskView) {
  return !task.id.startsWith("pending-finalize:") &&
    !(task.sessionId && task.id === `${task.kind}:${task.sessionId}` &&
      (task.kind === "post" || task.kind === "burn") && task.queuedAt == null);
}

/** 入库是收尾作业内的一个步骤。只有同一作业的下一次阶段转换才能界定它的结束。 */
function commitWindow(finalizeEvents: readonly TaskEvent[]) {
  const open = new Set<string>();
  let start: number | null = null;
  let end: number | null = null;
  for (const event of finalizeEvents) {
    if (!valid(event.at)) continue;
    if (event.stage === "commit" && event.state === "running") {
      start ??= event.at;
      open.add(event.taskId);
    } else if (open.delete(event.taskId)) {
      end = event.at;
    }
  }
  return { start, end: open.size ? null : end };
}

type TimelineInput = Pick<RunView, "id" | "stage" | "stages" | "tasks" | "startedAt" | "captureEndedAt">;

// 后端保留已成功的字幕文件供查阅，但会移除同片被后续尝试取代的异常。
// 同秒开始和结束时，仍在快照中的异常比该片的历史成功更能说明当前状态。
function currentExports(tasks: readonly TaskView[]) {
  const byClip = new Map<string | number, TaskView>();
  for (const task of tasks) {
    if (task.kind !== "danmaku") continue;
    const key = task.sessionId ?? task.clipIndex ?? task.id;
    const previous = byClip.get(key);
    if (previous) {
      if (task.startedAt < previous.startedAt) continue;
      if (task.startedAt === previous.startedAt) {
        if ((task.finishedAt ?? Infinity) < (previous.finishedAt ?? Infinity)) continue;
        if (task.finishedAt === previous.finishedAt && previous.state !== "done") continue;
      }
    }
    byClip.set(key, task);
  }
  return [...byClip.values()];
}

/** 录像的手动字幕导出没有独立阶段快照。概览、时间线和复制诊断共用同一结果。 */
export function stagesWithExports(run: Pick<RunView, "tasks" | "stages">, exports = currentExports(run.tasks)) {
  if (!exports.length || run.stages.some((stage) => stage.key === "exporting")) return run.stages;
  const current = exports.find((task) => task.state === "running") ??
    exports.find((task) => task.state === "queued");
  const states = new Set(exports.map((task) => task.state));
  const state = current?.state ?? (states.size === 1 ? exports[0].state
    : states.has("done") ? "partial" : states.has("failed") ? "failed" : "interrupted");
  return [...run.stages, { key: "exporting", state, percent: current?.percent ?? null, detail: null }];
}

// 任务时钟只有整秒精度。仅比较本次终态事件，不能拿片号或旧页中的进度顺序猜测。
function latestIssueTask(failures: TaskView[], events: TaskEvent[]) {
  if (failures.length < 2) return failures[0] ?? null;
  const at = last(failures.map((task) => task.finishedAt ?? task.startedAt));
  const tied = failures.filter((task) => (task.finishedAt ?? task.startedAt) === at);
  if (tied.length === 1) return tied[0];
  const candidates = new Map(tied.map((task) => [task.id, task]));
  const seen = new Set<string>();
  let latest: TaskEvent | undefined;
  for (const event of events) {
    const task = candidates.get(event.taskId);
    if (!task || event.at !== task.finishedAt || event.state !== task.state || event.id <= 0) continue;
    seen.add(task.id);
    if (!latest || event.id > latest.id) latest = event;
  }
  return latest && seen.size === tied.length ? candidates.get(latest.taskId) ?? null : null;
}

/** 只在明确展开时渲染整个事件窗口。检索定位保留真实 ID，不用结果摘要冒充命中。 */
export function timelineEventRows(source: TaskEvent[], expanded: boolean, targetId: number | null) {
  if (expanded) return source;
  if (targetId == null) return [];
  const hit = source.find((event) => event.id === targetId);
  return hit ? [hit] : [];
}

/** 阶段快照决定最终状态，任务给出跨分页的起止边界。事件只补充可证实的细节。 */
export function stageTimeline(
  run: TimelineInput,
  events: readonly TaskEvent[],
  hasOlder: boolean,
  pinnedOlder: boolean,
) {
  const standalone = run.id.startsWith("task:") && run.stages.length === 1;
  const exports = standalone ? [] : currentExports(run.tasks);
  const stages = new Map(stagesWithExports(run, exports).map((stage) => [stage.key, stage]));
  const keyFor = (kind: string) => {
    if (standalone) return run.stages[0].key;
    const key = stageKey(kind);
    return key === "post" && stages.has("postprocessing") ? "postprocessing" : key;
  };
  const tasksById = new Map(run.tasks.map((task) => [task.id, task]));
  const eventsByKey = new Map<string, TaskEvent[]>();
  for (const event of events) {
    // 与后端 task_view 一致，旧版本的 job: 收尾曾写作 post。
    const kind = event.kind === "post" && event.taskId.startsWith("job:") ? "finalize" : event.kind;
    const key = keyFor(tasksById.get(event.taskId)?.kind ?? kind);
    const group = eventsByKey.get(key);
    if (group) group.push(event);
    else eventsByKey.set(key, [event]);
  }

  // 缺少导出任务时可用事件补行。锁定旧页时不将旧进度当成当前状态。
  for (const key of ["exporting", "thumbnail"]) {
    if (stages.has(key)) continue;
    const task = key === "thumbnail" ? run.tasks.find((item) => keyFor(item.kind) === key) : undefined;
    const event = !pinnedOlder ? eventsByKey.get(key)?.at(-1) : undefined;
    const source = task ?? event;
    if (source) stages.set(key, { key, state: source.state, percent: source.percent, detail: null });
  }

  const rows = Array.from(stages.values(), (stage) => {
    const tasks = stage.key === "exporting" && !standalone ? exports :
      run.tasks.filter((task) => keyFor(task.kind) === stage.key);
    const clocks = tasks.filter(hasTaskClock);
    const group = eventsByKey.get(stage.key) ?? [];
    const current = tasks.find((task) => task.state === "running");
    const queued = !current && (stage.state === "active" || stage.state === "pending" || stage.state === "queued")
      ? tasks.find((task) => task.state === "queued") : undefined;
    const active = !queued && running(stage.state);
    const inactive = stage.state === "pending" || stage.state === "skipped";
    let eventIssue: string | null = null;
    let eventEnd: number | null = null;
    const failures = tasks.filter((task) => failed(task.state));
    const latestFailure = latestIssueTask(failures, group);
    const hadFailure = failures.length > 0 || group.some((event) => failed(event.state));
    const steps = new Set<string>();
    for (const event of group) {
      if (failed(event.state)) {
        eventIssue = event.message ? event.message : null;
      }
      if (!isSessionNotice(event) &&
          (event.state === stage.state || stage.state === "partial") &&
          ["done", "failed", "cancelled", "interrupted"].includes(event.state)) {
        eventEnd = event.at;
      }
      if (event.stage !== stage.key && Object.hasOwn(STEP_LABELS, event.stage)) {
        steps.add(STEP_LABELS[event.stage as keyof typeof STEP_LABELS]);
      }
    }

    let start = first(clocks.map((task) => task.startedAt));
    let end = last(clocks.map((task) => task.finishedAt));
    // 分页第一条可能已是 91% 的进度，最后一条也可能仍在运行。
    // 队列和开始记录可作起点，只有终态可作终点。录制和收尾提示没有作业时钟。
    if (!hasOlder) {
      start ??= group.find((event) =>
        !isSessionNotice(event) &&
        (event.state === "queued" || (event.state === "running" &&
          ["preparing", "finalizing", "recording", "thumbnail", "commit"].includes(event.stage))))?.at ?? null;
    }
    if (!pinnedOlder) end ??= eventEnd;
    if (stage.key === "record") {
      if (run.stage === "starting") start = null;
      else if (valid(run.startedAt)) start = run.startedAt;
      if (valid(run.captureEndedAt)) end = run.captureEndedAt;
    } else if (stage.key === "commit") {
      const window = commitWindow(eventsByKey.get("finalize") ?? []);
      start ??= window.start;
      end ??= window.end;
    }
    if (inactive || queued || !valid(start)) start = null;
    if (inactive || active || queued || !valid(end) || (start != null && end < start)) end = null;
    const showIssue = failed(stage.state) || stage.state === "partial";
    // 烧录失败的阶段详情来自组内首个有错误的片段，不能与按完成时间选出的失败混用。
    // 仅在时间线中省略这条无片号的原因，保留成功文件、取消说明及其它阶段的元数据。
    const hideBurnDetail = stage.key === "burn" && showIssue && hadFailure;
    const ambiguousIssue = showIssue && failures.length > 1 && !latestFailure;
    return {
      stage: hideBurnDetail ? { ...stage, detail: null } : stage,
      start, end, active, queued, current,
      steps: [...steps],
      // 有当前失败任务时只以该任务当次证据为准：message 为空也不借用其他分片或旧事件的原因。
      ambiguousIssue,
      issue: showIssue && !ambiguousIssue
        ? latestFailure
          ? (latestFailure.message ?? "")
          : eventIssue
        : null,
      issueTask: showIssue && latestFailure ? latestFailure : null,
      failureCount: failures.length,
      hadFailure: hadFailure && !showIssue,
    };
  });

  // 烧录、入库、补导等可能并行或晚于其它阶段。只重排有时钟的行，缺时刻的阶段留在原位。
  const time = (row: typeof rows[number]) =>
    row.start ?? (valid(row.queued?.queuedAt) ? row.queued.queuedAt : row.end);
  const ordered = rows.filter((row) => time(row) != null)
    .sort((a, b) => time(a)! - time(b)!);
  let index = 0;
  return rows.map((row) => time(row) == null ? row : ordered[index++]);
}

/** 只显示固定的时刻。跨日和后续补做的任务带日期，不把刷新时间当作结束时刻。 */
export function stageTimeRange(
  row: { start: number | null; end: number | null; active: boolean },
  runStart: number,
  t: (key: string) => string,
) {
  const start = dateTimeParts(row.start);
  const end = dateTimeParts(row.end);
  const date = dateTimeParts(runStart)?.date;
  const showDate = (start && start.date !== date) || (end && end.date !== date);
  const clock = (parts: NonNullable<typeof start>) =>
    showDate ? parts.date + " " + parts.time : parts.time;
  if (start && end) return clock(start) + " – " + clock(end);
  if (start && row.active) return clock(start) + " – " + t("taskDetail.untilNow");
  if (start) return t("tasks.detailStarted") + " " + clock(start);
  if (end) return t("tasks.detailEnded") + " " + clock(end);
  return "—";
}
