/**
 * Fullscreen API 与播放统计的兼容层。
 *
 * macOS 11–12 的 WKWebView 只有带 `webkit` 前缀的全屏 API 与
 * `getVideoPlaybackQuality` 可能缺失；这里统一给出能力判断与回退，
 * 避免不支持的 WebView 直接抛未捕获异常。
 */

type WebkitDocument = Document & {
  webkitFullscreenElement?: Element | null;
  webkitExitFullscreen?: () => Promise<void> | void;
};

type WebkitElement = HTMLElement & {
  webkitRequestFullscreen?: () => Promise<void> | void;
};

function currentDocument(doc?: Document | null): Document | null {
  if (doc) return doc;
  return typeof document === "undefined" ? null : document;
}

export function documentFullscreenElement(doc?: Document | null): Element | null {
  const target = currentDocument(doc) as WebkitDocument | null;
  if (!target) return null;
  return target.fullscreenElement ?? target.webkitFullscreenElement ?? null;
}

export function isInsideDocumentFullscreen(element: Element | null | undefined, doc?: Document | null): boolean {
  if (!element) return false;
  // 回放等独立播放器按实际 DOM 全屏元素判断，直播观看区由窗口管理。
  return documentFullscreenElement(doc)?.contains(element) ?? false;
}

function normalizeFullscreenResult(result: unknown): Promise<void> {
  if (result && typeof (result as Promise<void>).then === "function") {
    return Promise.resolve(result as Promise<void>);
  }
  return Promise.resolve();
}

export function requestDocumentFullscreen(element: HTMLElement | null | undefined): Promise<void> {
  if (!element) return Promise.resolve();
  const target = element as WebkitElement;
  try {
    const request = target.requestFullscreen ?? target.webkitRequestFullscreen;
    if (typeof request !== "function") return Promise.resolve();
    return normalizeFullscreenResult(request.call(target));
  } catch (err) {
    return Promise.reject(err);
  }
}

export function exitDocumentFullscreen(doc?: Document | null): Promise<void> {
  const target = currentDocument(doc) as WebkitDocument | null;
  if (!target) return Promise.resolve();
  try {
    const exit = target.exitFullscreen ?? target.webkitExitFullscreen;
    if (typeof exit !== "function") return Promise.resolve();
    return normalizeFullscreenResult(exit.call(target));
  } catch (err) {
    return Promise.reject(err);
  }
}

/**
 * 嵌套全屏（窗口全屏 + 单格 DOM 全屏）逐级退出：先内层 DOM 全屏，再外层窗口全屏。
 * 浏览器/WKWebView 原生退出单格 DOM 全屏时可能先派发 fullscreenchange 再派发 Escape keydown；
 * 此时 DOM 元素已被清空，但 250ms 宽限窗内本次 Escape 只应消费掉，绝不顺手退出窗口全屏。
 */
export function resolveFullscreenEscapeAction(
  hasDomFullscreen: boolean,
  windowFullscreen: boolean,
  domRecentlyExited = false,
): "exit-dom" | "exit-window" | "consume" | "none" {
  if (hasDomFullscreen) return "exit-dom";
  if (domRecentlyExited) return "consume";
  if (windowFullscreen) return "exit-window";
  return "none";
}

export const DOM_FULLSCREEN_EXIT_GRACE_MS = 250;

export type VideoPlaybackQualityLike = {
  droppedVideoFrames?: number;
  totalVideoFrames?: number;
};

/** 安全读取视频播放质量；旧 WebView 没有该方法时返回零基线而不是抛错。 */
export function readVideoPlaybackQuality(video: HTMLVideoElement | null | undefined): Required<VideoPlaybackQualityLike> {
  if (!video) return { droppedVideoFrames: 0, totalVideoFrames: 0 };
  try {
    const read = video.getVideoPlaybackQuality;
    const quality = typeof read === "function" ? read.call(video) : null;
    return {
      droppedVideoFrames: quality?.droppedVideoFrames ?? 0,
      totalVideoFrames: quality?.totalVideoFrames ?? 0,
    };
  } catch {
    return { droppedVideoFrames: 0, totalVideoFrames: 0 };
  }
}
