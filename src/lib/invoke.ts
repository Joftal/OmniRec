import { invoke as tauriInvoke } from "@tauri-apps/api/core";
import { isCancellationInfoLog } from "./retryCancellation.ts";
import { formatUnknown, logUi, logUiError } from "./uiLog";

// 统一的 IPC 入口：普通命令失败先记一条界面错误，再把原错误抛给调用方。
// 实际重试命令的明确用户取消终态只记 info，避免把正常取消显示成错误；
// ui_log 自己失败时跳过，避免递归。
export async function invoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await tauriInvoke<T>(command, args);
  } catch (err) {
    if (command !== "ui_log") {
      if (isCancellationInfoLog(command, err)) {
        logUi("info", formatUnknown(err), "ipc:" + command);
      } else {
        logUiError(err, "ipc:" + command);
      }
    }
    throw err;
  }
}
