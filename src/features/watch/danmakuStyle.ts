import type { DanmakuFontFamily, DanmakuOutline } from "../../lib/danmakuPrefs";

/** B 站弹幕的基准字号（textData.size 默认 25），不是最终的屏幕字号。 */
export const DANMAKU_BASE_FONT = 25;

/** B 站大表情的默认缩放：1.6 × 1.125em = 1.8em。 */
export const DANMAKU_LARGE_EMOTE_SCALE = 1.8;

// Unicode emoji 也走 Canvas 文本绘制，字体栈末尾必须带系统彩色 emoji 字体，
// 否则 Windows/macOS 会把 emoji 画成单色轮廓或缺字方块。
const EMOJI_FALLBACK =
  '"Apple Color Emoji", "Segoe UI Emoji", "Noto Color Emoji", sans-serif';

// 默认字体栈对齐 B 站（SimHei / Microsoft JhengHei → macOS 回退到系统中文字体）。
// serif/kai 保留为 OmniRec 的额外选项。
export const DANMAKU_FONT_FAMILIES: Record<DanmakuFontFamily, string> = {
  // Arial 放在 PingFang 前：B 站在 macOS 上 SimHei 缺失时英文回退 Arial，中文再回退 PingFang。
  sans: `SimHei, "Microsoft JhengHei", Arial, Helvetica, "PingFang SC", "Heiti SC", ${EMOJI_FALLBACK}`,
  serif: `"Songti SC", SimSun, serif, ${EMOJI_FALLBACK}`,
  kai: `"Kaiti SC", KaiTi, STKaiti, serif, ${EMOJI_FALLBACK}`,
};

/**
 * B 站 fullScreenSync 的字号公式（danmaku-v2.js getFontSize）。
 *
 * 关掉「弹幕随屏幕缩放」时就是 25 × 用户倍率；打开时按播放器高度分档。
 * 注意 h <= 314 时 B 站返回固定 16px，不再乘用户倍率，这里保持同样的行为。
 */
export function bilibiliFontSize(
  height: number,
  fontScale: number,
  fullScreenSync: boolean,
): number {
  if (!fullScreenSync) return Math.max(12, DANMAKU_BASE_FONT * fontScale);
  const h = Math.max(0, height);
  const r = fontScale;
  let size: number;
  if (h <= 314) size = 16;
  else if (h <= 499) size = r * (0.0385 * h + 3.29);
  else if (h <= 608) size = r * (0.041 * h);
  else if (h <= 700) size = r * (0.022 * h + 12);
  else if (h <= 816) size = 27 * r;
  else if (h <= 980) size = r * (0.0365 * h - 2.5);
  else if (h <= 1300) size = r * (0.022 * h + 18.5);
  else size = 40 * r;
  return Math.max(12, size);
}

export function danmakuFontOf(
  sizePx: number,
  family: DanmakuFontFamily,
  bold: boolean,
): string {
  const size = Math.max(1, Math.round(sizePx * 100) / 100);
  return `${bold ? 700 : 400} ${size}px ${DANMAKU_FONT_FAMILIES[family]}`;
}

/** 有界离屏精灵缓存：高密度弹幕下把每帧 5 次带模糊重绘降为 1 次位图拷贝。 */
export const MAX_DANMAKU_SPRITE_CACHE = 256;
const MAX_DANMAKU_SPRITE_SIDE = 4096;

type HeavySprite = {
  canvas: HTMLCanvasElement;
  originX: number;
  originY: number;
  width: number;
  height: number;
};

const heavySpriteCache = new Map<string, HeavySprite>();

export function clearDanmakuSpriteCache(): void {
  heavySpriteCache.clear();
}

export function danmakuSpriteCacheSize(): number {
  return heavySpriteCache.size;
}

function drawHeavyFallback(
  ctx: CanvasRenderingContext2D,
  text: string,
  x: number,
  y: number,
): void {
  ctx.save();
  ctx.lineJoin = "round";
  ctx.strokeStyle = "rgba(0, 0, 0, 0.78)";
  ctx.lineWidth = 2.5;
  ctx.strokeText(text, x, y);
  ctx.fillText(text, x, y);
  ctx.restore();
}

function heavySpriteFor(
  ctx: CanvasRenderingContext2D,
  text: string,
  shadowScale: number,
): HeavySprite | null {
  if (typeof document === "undefined" || typeof document.createElement !== "function") return null;
  if (typeof ctx.fillText !== "function" || typeof ctx.drawImage !== "function") return null;
  if (typeof ctx.measureText !== "function" || !text) return null;
  if (typeof ctx.font !== "string" || typeof ctx.fillStyle !== "string") return null;
  // 只缓存默认左对齐/字母基线的绘制；其他对齐方式保持直接绘制，避免偏移错位。
  if (ctx.textAlign && ctx.textAlign !== "left" && ctx.textAlign !== "start") return null;
  if (ctx.textBaseline && ctx.textBaseline !== "alphabetic") return null;
  const shadowColor = "#000000";
  const key = [ctx.font, ctx.fillStyle, shadowColor, shadowScale, text].join("|");
  const cached = heavySpriteCache.get(key);
  if (cached) {
    // LRU：命中后移到队尾，超限时先淘汰最久未用的条目。
    heavySpriteCache.delete(key);
    heavySpriteCache.set(key, cached);
    return cached;
  }
  let metrics: TextMetrics;
  try {
    metrics = ctx.measureText(text);
  } catch {
    return null;
  }
  const fontMatch = /(\d+(?:\.\d+)?)px/.exec(ctx.font);
  const fontSize = fontMatch ? Number(fontMatch[1]) : 25;
  const ascent =
    metrics.fontBoundingBoxAscent ?? metrics.actualBoundingBoxAscent ?? fontSize * 0.9;
  const descent =
    metrics.fontBoundingBoxDescent ?? metrics.actualBoundingBoxDescent ?? fontSize * 0.25;
  const textWidth = metrics.width;
  if (
    !Number.isFinite(textWidth) ||
    textWidth <= 0 ||
    !Number.isFinite(ascent) ||
    !Number.isFinite(descent)
  ) {
    return null;
  }
  const actualLeft = Number.isFinite(metrics.actualBoundingBoxLeft) ? metrics.actualBoundingBoxLeft : 0;
  const actualRight = Number.isFinite(metrics.actualBoundingBoxRight) ? metrics.actualBoundingBoxRight : textWidth;
  const leftOverhang = Math.max(0, actualLeft);
  const rightExtent = Math.max(textWidth, actualRight);
  const pad = Math.ceil(2 * shadowScale + 2);
  const width = Math.ceil(leftOverhang + rightExtent + pad * 2);
  const height = Math.ceil(Math.max(0, ascent) + Math.max(0, descent) + pad * 2);
  const pixelWidth = Math.ceil(width * shadowScale);
  const pixelHeight = Math.ceil(height * shadowScale);
  if (
    width <= 0 ||
    height <= 0 ||
    pixelWidth <= 0 ||
    pixelHeight <= 0 ||
    pixelWidth > MAX_DANMAKU_SPRITE_SIDE ||
    pixelHeight > MAX_DANMAKU_SPRITE_SIDE
  ) {
    return null;
  }
  const canvas = document.createElement("canvas");
  canvas.width = pixelWidth;
  canvas.height = pixelHeight;
  const spriteCtx = canvas.getContext("2d");
  if (!spriteCtx || typeof spriteCtx.fillText !== "function") return null;
  spriteCtx.setTransform?.(shadowScale, 0, 0, shadowScale, 0, 0);
  spriteCtx.font = ctx.font;
  spriteCtx.fillStyle = ctx.fillStyle;
  spriteCtx.textAlign = "left";
  spriteCtx.textBaseline = "alphabetic";
  spriteCtx.shadowColor = shadowColor;
  spriteCtx.shadowBlur = 1 * shadowScale;
  const originX = pad + leftOverhang;
  const originY = pad + Math.max(0, ascent);
  for (const [dx, dy] of [
    [1, 0],
    [0, 1],
    [0, -1],
    [-1, 0],
  ] as const) {
    spriteCtx.shadowOffsetX = dx * shadowScale;
    spriteCtx.shadowOffsetY = dy * shadowScale;
    spriteCtx.fillText(text, originX, originY);
  }
  spriteCtx.shadowColor = "transparent";
  spriteCtx.shadowBlur = 0;
  spriteCtx.shadowOffsetX = 0;
  spriteCtx.shadowOffsetY = 0;
  spriteCtx.fillText(text, originX, originY);
  const sprite = { canvas, originX, originY, width, height };
  if (heavySpriteCache.size >= MAX_DANMAKU_SPRITE_CACHE) {
    const oldest = heavySpriteCache.keys().next().value;
    if (oldest !== undefined) heavySpriteCache.delete(oldest);
  }
  heavySpriteCache.set(key, sprite);
  return sprite;
}

/**
 * 绘制一条弹幕文字；Canvas 与设置面板预览共用，避免两处观感不一致。
 *
 * 重墨不是 4px 描边：B 站实测是四向各 1px、模糊 1px 的黑色投影
 * （text-shadow: 1px 0 1px, 0 1px 1px, 0 -1px 1px, -1px 0 1px）。
 * 用 strokeText 会把字压成一圈很粗的黑边，和 B 站差很远。
 * 首次按字体/颜色/阴影/DPR/文本在离屏 Canvas 绘制一次重影并缓存，之后直接贴图。
 */
export function drawDanmakuText(
  ctx: CanvasRenderingContext2D,
  text: string,
  x: number,
  y: number,
  outline: DanmakuOutline,
  dpr = 1,
): void {
  const shadowScale = Number.isFinite(dpr) && dpr > 0 ? dpr : 1;
  if (outline === "heavy") {
    const sprite = heavySpriteFor(ctx, text, shadowScale);
    if (sprite) {
      ctx.drawImage(
        sprite.canvas,
        x - sprite.originX,
        y - sprite.originY,
        sprite.width,
        sprite.height,
      );
      return;
    }
    drawHeavyFallback(ctx, text, x, y);
    return;
  }

  ctx.lineJoin = "round";
  ctx.strokeStyle = "rgba(0, 0, 0, 0.78)";
  ctx.lineWidth = outline === "outline" ? 2.5 : 1.5;
  if (outline === "shadow45") {
    ctx.shadowColor = "rgba(0, 0, 0, 0.85)";
    ctx.shadowOffsetX = 1.5 * shadowScale;
    ctx.shadowOffsetY = 1.5 * shadowScale;
    ctx.shadowBlur = 0;
  } else {
    ctx.shadowColor = "transparent";
    ctx.shadowOffsetX = 0;
    ctx.shadowOffsetY = 0;
    ctx.shadowBlur = 0;
  }
  ctx.strokeText(text, x, y);
  ctx.fillText(text, x, y);
  ctx.shadowColor = "transparent";
  ctx.shadowOffsetX = 0;
  ctx.shadowOffsetY = 0;
  ctx.shadowBlur = 0;
}
