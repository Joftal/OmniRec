/**
 * 媒体封面与视频画面边角胶囊的共享样式常量。
 *
 * 供录制文件卡片封面以及观看页左下角弹幕状态提示复用，
 * 统一圆角、半透明深底与轻毛玻璃，避免各页面样式漂移。
 */
export const MEDIA_CORNER_BADGE_SURFACE =
  "rounded-badge bg-black/60 backdrop-blur-[2px]";

/** 单行紧凑边角胶囊（封装/派生状态、时长、弹幕数）。 */
export const MEDIA_CORNER_BADGE =
  `${MEDIA_CORNER_BADGE_SURFACE} px-1.5 py-[3px] leading-none`;

/** 可点击的边角胶囊按钮（取消后处理、失败重试）。 */
export const MEDIA_CORNER_BADGE_BUTTON =
  `focus-ring pointer-events-auto ${MEDIA_CORNER_BADGE} hover:bg-black/80`;
