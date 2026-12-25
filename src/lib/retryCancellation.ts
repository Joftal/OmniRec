/**
 * 任务重试类文件与 IPC 日志共用的纯取消终态判定（无业务/运行时依赖）。
 * 后端取消终态在部分链路仍以 AppError::User 的本地化字符串返回；
 * 这里优先识别结构化取消状态，并对无结构化标记的错误严格比对已有中英文取消消息，
 * 避免把包含“已取消”的真实失败（例如“只有失败或已取消的后处理才能重试”）误判为取消。
 */
const CANCEL_OUTCOME_MESSAGES = new Set([
  "后处理已取消",
  "Post-processing was cancelled.",
  "Post-processing cancelled",
  "应用正在退出",
  "The app is quitting.",
  "烧录已取消",
  "Burn cancelled",
  "合并已取消",
  "The merge was cancelled.",
  "应用正在退出，合并已取消",
  "The app is exiting; the merge was cancelled.",
]);

/** 只有这些实际重试 IPC 命令的明确取消终态才可降为 info 日志，避免按文案扩散到其他命令。 */
export const RETRY_CANCEL_COMMANDS = [
  "post_retry",
  "session_burn_retry",
  "finalize_retry",
] as const;

const RETRY_CANCEL_COMMAND_SET: ReadonlySet<string> = new Set(RETRY_CANCEL_COMMANDS);

export function isRetryCancelCommand(command: string): boolean {
  return RETRY_CANCEL_COMMAND_SET.has(command);
}

export function isRetryCancellation(error: unknown): boolean {
  if (typeof error === "string") {
    return CANCEL_OUTCOME_MESSAGES.has(error.trim());
  }
  if (!error || typeof error !== "object") return false;
  const record = error as {
    code?: unknown;
    message?: unknown;
    state?: unknown;
    cancelled?: unknown;
    canceled?: unknown;
  };
  if (record.cancelled === true || record.canceled === true) return true;
  const state = typeof record.state === "string" ? record.state.trim().toLowerCase() : "";
  if (state === "cancelled" || state === "canceled") return true;
  const code = typeof record.code === "string" ? record.code.trim().toLowerCase() : "";
  if (code === "cancelled" || code === "canceled") return true;
  const message = typeof record.message === "string" ? record.message.trim() : "";
  if (!message) return false;
  if (code && code !== "user") return false;
  return CANCEL_OUTCOME_MESSAGES.has(message);
}

/** 仅当命令属于实际重试命令且错误为明确取消终态时为真。 */
export function isRetryCommandCancellation(command: string, error: unknown): boolean {
  return isRetryCancelCommand(command) && isRetryCancellation(error);
}

/** 可降级为 info 日志的取消终态命令：明确取消的重试与合并；其他命令保持错误级别。 */
export const CANCELLATION_LOG_COMMANDS = [
  ...RETRY_CANCEL_COMMANDS,
  "sessions_merge",
] as const;

const CANCELLATION_LOG_COMMAND_SET: ReadonlySet<string> = new Set(
  CANCELLATION_LOG_COMMANDS,
);

export function isCancellationInfoLog(command: string, error: unknown): boolean {
  return CANCELLATION_LOG_COMMAND_SET.has(command) && isRetryCancellation(error);
}
