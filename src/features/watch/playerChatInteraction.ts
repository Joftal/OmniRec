/**
 * 直播播放器交互的纯决策：音量浮层的 Esc 层级、窄格弹幕设置浮层的定位，
 * 以及矮播放器里音量浮层的紧凑档位。独立于 React/DOM，便于定向回归。
 */

export type PlayerVolumeEscapeInput = {
  key: string;
  /** 仅直播工作区的播放器允许消费工作区层级；回放/独立播放器保持原逻辑。 */
  liveWorkspace: boolean;
  volumeOpen: boolean;
  /** 弹幕设置、画质/线路菜单、抽屉、布局或其他对话/菜单层已打开。 */
  higherLayer?: boolean;
  composing?: boolean;
  editable?: boolean;
  defaultPrevented?: boolean;
  metaKey?: boolean;
  ctrlKey?: boolean;
  altKey?: boolean;
};

export type PlayerVolumeEscapeResult =
  | "ignore"
  | "yield"
  | "pass"
  | "close-volume";

/**
 * 音量浮层的 Esc 优先级：输入法/可编辑控件与修饰键不抢；已有更高浮层时不抢；
 * 只有直播工作区且音量层确实打开时消费一次。阅读退出与全屏退出仍交给工作区。
 */
export function resolvePlayerVolumeEscape(
  input: PlayerVolumeEscapeInput,
): PlayerVolumeEscapeResult {
  if (input.key !== "Escape") return "ignore";
  if (input.defaultPrevented) return "yield";
  if (input.composing || input.editable) return "ignore";
  if (input.metaKey || input.ctrlKey || input.altKey) return "ignore";
  if (!input.liveWorkspace || !input.volumeOpen) return "pass";
  if (input.higherLayer) return "yield";
  return "close-volume";
}

/**
 * 多格同时存在未收起的音量层时，只让焦点所在层（其次鼠标悬停层，最后首个）
 * 消费本次 Escape；其余格子不跟随关闭或退出。
 */
export function selectOpenVolumeLayerOwner<T>(
  layers: readonly T[],
  isFocused: (layer: T) => boolean,
  isHovered: (layer: T) => boolean,
): T | null {
  if (layers.length === 0) return null;
  const focused = layers.find(isFocused);
  if (focused !== undefined) return focused;
  const hovered = layers.find(isHovered);
  if (hovered !== undefined) return hovered;
  return layers[0] ?? null;
}

/** 播放器高度不足时 110px 音量浮层会顶出上沿；在 162px 自动下置最小视频高以下收紧。 */
export const COMPACT_VOLUME_MAX_HEIGHT = 158;

export function resolveVolumePopoverDensity(shellHeight: number): "compact" | "regular" {
  return Number.isFinite(shellHeight) && shellHeight > 0 && shellHeight <= COMPACT_VOLUME_MAX_HEIGHT
    ? "compact"
    : "regular";
}

export type PlayerRect = {
  left: number;
  top: number;
  width: number;
  height: number;
};

export type PlayerViewport = {
  width: number;
  height: number;
};

export type PlayerSettingsPanelInput = {
  shell: PlayerRect;
  viewport: PlayerViewport;
  preferredWidth?: number;
  edgeInset?: number;
  bottomInset?: number;
  margin?: number;
  gap?: number;
  /** 视口顶部被应用顶栏占用的绝对坐标；设置面板至少从其下方 margin 处开始。 */
  topInset?: number;
  comfortableHeight?: number;
};

export type PlayerSettingsPanelPlacement = {
  side: "above" | "below";
  left: number;
  width: number;
  top?: number;
  bottom?: number;
  maxHeight: number;
};

export const PLAYER_SETTINGS_PREFERRED_WIDTH = 298;
export const PLAYER_SETTINGS_EDGE_INSET = 18;
export const PLAYER_SETTINGS_BOTTOM_INSET = 38;
export const PLAYER_FLOATING_MARGIN = 8;
export const PLAYER_FLOATING_GAP = 6;
export const PLAYER_SETTINGS_COMFORT_HEIGHT = 420;

function finite(value: number): boolean {
  return Number.isFinite(value);
}

/**
 * 直播小格的设置面板不再被播放器高度裁剪：固定到可见视口内，水平沿用格子右侧
 * 18px 内缩并夹在视口边距内；默认在控件上方按原位置展开，若上方空间不足则选下方
 * 更大的一侧，maxHeight 限制在视口内滚动。宽高沿用原面板宽度/列宽上限。
 */
export function placePlayerSettingsPanel(
  input: PlayerSettingsPanelInput,
): PlayerSettingsPanelPlacement | null {
  const { shell, viewport } = input;
  if (
    !finite(shell.left) ||
    !finite(shell.top) ||
    !finite(shell.width) ||
    !finite(shell.height) ||
    !finite(viewport.width) ||
    !finite(viewport.height) ||
    shell.width <= 0 ||
    shell.height <= 0 ||
    viewport.width <= 0 ||
    viewport.height <= 0
  ) {
    return null;
  }
  const margin = input.margin ?? PLAYER_FLOATING_MARGIN;
  const gap = input.gap ?? PLAYER_FLOATING_GAP;
  const edgeInset = input.edgeInset ?? PLAYER_SETTINGS_EDGE_INSET;
  const bottomInset = input.bottomInset ?? PLAYER_SETTINGS_BOTTOM_INSET;
  const preferredWidth = input.preferredWidth ?? PLAYER_SETTINGS_PREFERRED_WIDTH;
  const comfortableHeight = input.comfortableHeight ?? PLAYER_SETTINGS_COMFORT_HEIGHT;
  if (!finite(margin) || !finite(gap) || margin < 0 || gap < 0) return null;
  if (!finite(edgeInset) || !finite(bottomInset) || !finite(preferredWidth) || !finite(comfortableHeight)) {
    return null;
  }
  const rawTopInset = input.topInset ?? 0;
  if (!finite(rawTopInset)) return null;
  const topBoundary = Math.min(viewport.height - margin, Math.max(margin, rawTopInset + margin));

  const width = Math.floor(
    Math.min(preferredWidth, shell.width - edgeInset * 2, viewport.width - margin * 2),
  );
  if (width <= 0) return null;

  const desiredLeft = shell.left + shell.width - edgeInset - width;
  const maxLeft = Math.max(margin, viewport.width - margin - width);
  const left = Math.round(Math.min(maxLeft, Math.max(margin, desiredLeft)));

  const shellBottom = shell.top + shell.height;
  const desiredBottom = shellBottom - bottomInset;
  const aboveAnchor = Math.min(viewport.height - margin, Math.max(topBoundary, desiredBottom));
  const aboveMax = Math.max(0, aboveAnchor - topBoundary);

  const belowAnchor = Math.max(topBoundary, shellBottom + gap);
  const belowMax = Math.max(0, viewport.height - margin - belowAnchor);

  const side: "above" | "below" =
    aboveMax >= comfortableHeight || aboveMax >= belowMax ? "above" : "below";
  if (side === "above") {
    return {
      side,
      left,
      width,
      bottom: Math.round(viewport.height - aboveAnchor),
      maxHeight: Math.floor(aboveMax),
    };
  }
  return {
    side,
    left,
    width,
    top: Math.round(belowAnchor),
    maxHeight: Math.floor(belowMax),
  };
}
