// 298 自动合并待办：复用录像页合并预览的规格、空间与弹幕副本文案；
// 所有格式化都保持纯函数，便于在无需 Tauri/DOM 的前端测试中核对。

import type { MergeSpace } from "../../lib/ipc";

export type AutoMergeTranslate = (key: string, params?: Record<string, string>) => string;

export type AutoMergePreviewLike = {
  transcode: boolean;
  width: number;
  height: number;
  removedMs: number;
  retained: number;
  durationMs: number;
  inputBytes: number;
  space?: MergeSpace;
  archiveBytes: number;
  legacyClips: number;
};

export function formatAutoMergeSize(bytes: number): string {
  if (bytes <= 0) return "—";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return value.toFixed(unit === 0 ? 0 : 1) + " " + units[unit];
}

/** 预计时长保留到百分之一秒，与录像页合并确认框一致。 */
export function formatAutoMergeDuration(ms: number): string {
  const total = Math.max(0, Math.round(ms / 10));
  const centis = total % 100;
  const totalSeconds = Math.floor(total / 100);
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  const tail = (hours > 0 ? pad(minutes) : String(minutes)) + ":" + pad(seconds) + "." + pad(centis);
  return hours > 0 ? hours + ":" + tail : tail;
}

/** 重合秒数最多保留两位小数，去掉多余的 0。 */
export function formatAutoMergeSeconds(ms: number): string {
  return String(Number((Math.max(0, ms) / 1000).toFixed(2)));
}

/** 两个确认入口直接展示同一份后端预检。实际开始合并时再次核对目标卷。 */
export function autoMergeSpaceText(
  preview: AutoMergePreviewLike,
  translate: AutoMergeTranslate,
  showAvailable = true,
): string {
  const input = formatAutoMergeSize(preview.inputBytes);
  const space = preview.space;
  if (!space || !(space.maxBytes >= space.minBytes && space.minBytes > 0 && space.requiredBytes > 0)) {
    return translate("media.mergeSpecSpaceUnknown", { input });
  }
  const estimate = translate("media.mergeSpecSpaceValue", {
    input,
    min: formatAutoMergeSize(space.minBytes),
    max: formatAutoMergeSize(space.maxBytes),
    required: formatAutoMergeSize(space.requiredBytes),
  });
  // 提交后磁盘占用可能已变化。重试重新预检后再显示可用量。
  if (!showAvailable) return estimate;
  const available = space.availableBytes;
  const free = available == null
    ? translate("media.mergeSpaceUnavailable")
    : translate(available < space.requiredBytes ? "media.mergeSpaceLow" : "media.mergeSpaceFree", {
        free: available === 0 ? "0 B" : formatAutoMergeSize(available),
      });
  return [estimate, free].join(" ");
}

export function autoMergeArchiveText(
  preview: AutoMergePreviewLike,
  translate: AutoMergeTranslate,
): string {
  if (preview.archiveBytes > 0) {
    return translate("media.mergeSpecArchiveValue", {
      size: formatAutoMergeSize(preview.archiveBytes),
    });
  }
  return translate(
    preview.legacyClips > 0
      ? "media.mergeSpecArchiveLegacyOnly"
      : "media.mergeSpecArchiveNone",
  );
}

export type AutoMergeRefreshTimers = {
  setTimeout(handler: () => void, delayMs: number): number;
  clearTimeout(handle: number): void;
};

/**
 * 预检弹窗标题/说明：预览未返回前使用中性“合并方案”，避免先显示“这些录像需要转码”
 * 再在无损预检返回后闪切；拿到明确方案后才显示转码/无损结论。
 */
export function autoMergeDialogPresentation(input: {
  hasPreview: boolean;
  transcode: boolean;
}): { titleKey: string; descriptionKey: string | null } {
  if (!input.hasPreview) {
    return { titleKey: "tasks.autoMergePlanTitle", descriptionKey: null };
  }
  if (input.transcode) {
    return {
      titleKey: "media.mergeTranscodeTitle",
      descriptionKey: "media.mergeTranscodeDesc",
    };
  }
  return { titleKey: "tasks.autoMergeLosslessTitle", descriptionKey: null };
}

/**
 * auto-merge://changed 可能成串到达：只在前台合并成一次刷新。
 * 后台（窗口隐藏或系统托盘）不排队补刷，回到前台由任务页既有可见性轮询刷新一次。
 */
export function createAutoMergeRefresh(
  refresh: () => void,
  options: {
    delayMs?: number;
    isBackground?: () => boolean;
    timers?: AutoMergeRefreshTimers;
  } = {},
) {
  const delayMs = options.delayMs ?? 250;
  const isBackground = options.isBackground ?? (() => false);
  const timers: AutoMergeRefreshTimers = options.timers ?? {
    setTimeout: (handler, ms) => globalThis.setTimeout(handler, ms) as unknown as number,
    clearTimeout: (handle) => globalThis.clearTimeout(handle),
  };
  let timer: number | null = null;
  let disposed = false;

  const cancel = () => {
    if (timer === null) return;
    timers.clearTimeout(timer);
    timer = null;
  };

  const trigger = () => {
    if (disposed || isBackground()) return;
    cancel();
    timer = timers.setTimeout(() => {
      timer = null;
      if (!disposed && !isBackground()) refresh();
    }, delayMs);
  };

  // 用户主动操作后的刷新立即执行，并取消事件刚排入的同一拍刷新。
  const triggerNow = () => {
    if (disposed || isBackground()) return;
    cancel();
    refresh();
  };

  const setBackground = (background: boolean) => {
    if (background) cancel();
  };

  const dispose = () => {
    disposed = true;
    cancel();
  };

  return { trigger, triggerNow, setBackground, dispose };
}
