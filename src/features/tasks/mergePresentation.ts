import type { RunView } from "../../lib/bindings/RunView";

export type MergeRunKind = "output" | "task";

// 成片以实际登记的来源为准。旧成片的任务历史可能已清理，仍有已完成的合并阶段。
export function mergeRunKind(run: Pick<RunView, "id" | "tasks" | "stages">): MergeRunKind | null {
  if (
    run.id.startsWith("session:") &&
    run.stages.some((stage) => stage.key === "merging" && stage.state === "done")
  ) return "output";
  return run.tasks.some((task) => task.kind === "merge") ? "task" : null;
}

// 合并完成时 Run 从独立任务变为成片，已打开的详情按同一个任务编号切到成片时间线。
export function mergedSelection(current: string | null, runs: RunView[]): string | null {
  if (!current?.startsWith("task:")) return current;
  const jobId = current.slice("task:".length);
  const output = runs.find((run) =>
    run.id.startsWith("session:") &&
    run.tasks.some((task) => task.id === jobId && task.kind === "merge" && task.state === "done"),
  );
  return output?.id ?? current;
}
