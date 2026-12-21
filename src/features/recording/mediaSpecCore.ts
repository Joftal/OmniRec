export type MediaSpecInput = {
  quality?: string | null;
  videoWidth?: number | null;
  videoHeight?: number | null;
  mediaKind?: "recording" | "merge" | null;
  outputMixedDimensions?: boolean | null;
  specsMixed?: boolean | null;
};

export type MediaSpecTranslate = (
  key: string,
  params?: Record<string, string>,
) => string;

export type MediaSpecFormatOptions = {
  localizeQuality?: (value: string) => string;
};

const FORMAT_OR_CODEC_TOKENS = new Set([
  "flv",
  "http-flv",
  "hls",
  "ts",
  "fmp4",
  "mp4",
  "mkv",
  "m3u8",
  "hls/ts",
  "hls/fmp4",
  "mpeg-ts",
  "mpegts",
  "h264",
  "h.264",
  "avc",
  "h265",
  "h.265",
  "hevc",
  "av1",
  "vp9",
  "aac",
  "未知编码",
  "unknown codec",
]);

/**
 * 去掉平台实际画质名尾部的格式/编码后缀（如 `2K · FLV · H.264` -> `2K`），
 * 保留真实档位信息；若剔除后为空则返回 null，绝不按分辨率猜测画质。
 */
export function stripQualityMediaSuffix(
  value: string | null | undefined,
): string | null {
  if (typeof value !== "string") return null;
  const parts = value
    .split(/\s*·\s*/)
    .map((part) => part.trim())
    .filter(Boolean);
  while (
    parts.length > 0 &&
    FORMAT_OR_CODEC_TOKENS.has(parts[parts.length - 1].toLowerCase())
  ) {
    parts.pop();
  }
  return parts.length > 0 ? parts.join(" · ") : null;
}

const FRAME_RATE_TAG_RE =
  /^(?:高帧(?:率|数)(?:\s*\d+)?|\d+\s*(?:帧|fps)|high\s+frame\s+(?:rate|count))$/i;
const TAG_SEPARATOR_RE = /\s*(?:·|,|，|\/)\s*/;
const BARE_FRAME_RATE_SUFFIX_RE =
  /\s*(?:高帧(?:率|数)(?:\s*\d+)?|\d+\s*(?:帧|fps)|high\s+frame\s+(?:rate|count))\s*$/i;

/**
 * 只移除附加的帧率标签（高帧率/高帧数/60帧/60fps 等）；
 * 括号内的 HDR、杜比、码率、编码等区分信息必须保留。
 */
function normalizeFrameRateTags(value: string): string {
  let base = value.trim();
  const keptGroups: string[] = [];
  while (base) {
    const match = /^(.*?)\s*[（(]([^（）()]*)[）)]\s*$/.exec(base);
    if (!match) break;
    const prefix = match[1].trimEnd();
    if (!prefix) break;
    const tags = match[2]
      .split(TAG_SEPARATOR_RE)
      .map((part) => part.trim())
      .filter(Boolean);
    if (tags.length === 0) break;
    const kept = tags
      .filter((tag) => !FRAME_RATE_TAG_RE.test(tag))
      .sort((a, b) => {
        const left = a.toLowerCase();
        const right = b.toLowerCase();
        return left < right ? -1 : left > right ? 1 : 0;
      });
    if (kept.length > 0) keptGroups.unshift(`(${kept.join("·")})`);
    base = prefix;
  }
  let out = base;
  while (out) {
    const next = out.replace(BARE_FRAME_RATE_SUFFIX_RE, "").trimEnd();
    if (next === out) break;
    out = next;
  }
  return `${out}${keptGroups.join("")}`;
}

/**
 * 档位身份比较键：只用于判断展示名是否真的变化，忽略格式/编码后缀、
 * 同档附加的帧率标签、空白与大小写；括号内的 HDR/杜比/码率/编码等仍保留。
 * 绝不用于生成显示文案。
 */
export function qualityIdentityKey(value: string | null | undefined): string | null {
  const stripped = stripQualityMediaSuffix(value);
  if (!stripped) return null;
  const base = normalizeFrameRateTags(stripped);
  if (!base) return null;
  const compact = base.replace(/\s+/g, "").toLowerCase();
  return compact || null;
}

/** 仅在宽高均为正整数时返回 `宽 × 高`（乘号 U+00D7）；其余情况返回 null。 */
export function formatMediaDimensions(
  width: number | null | undefined,
  height: number | null | undefined,
): string | null {
  if (
    typeof width !== "number" ||
    typeof height !== "number" ||
    !Number.isInteger(width) ||
    !Number.isInteger(height) ||
    width <= 0 ||
    height <= 0
  ) {
    return null;
  }
  return `${width} × ${height}`;
}

/**
 * 统一格式化录制规格与合并输出规格的纯函数本体（无浏览器/i18n 初始化副作用）。
 * - `mediaKind === "merge"`：始终走输出规格文案，映射 `outputMixedDimensions`，忽略 `quality` 与 `specsMixed`。
 * - `specsMixed === true`：显示多段规格不一致。
 * - 其余：输出 `实际画质 · 宽 × 高`，缺失部分保留“待确认”占位。
 */
export function formatMediaSpec(
  spec: MediaSpecInput | null | undefined,
  translate: MediaSpecTranslate,
  options: MediaSpecFormatOptions = {},
): string {
  if (spec?.mediaKind === "merge") {
    const dimensions = formatMediaDimensions(spec.videoWidth, spec.videoHeight);
    if (!dimensions) return translate("mediaSpec.mergePending");
    return spec.outputMixedDimensions === true
      ? translate("mediaSpec.mergeMixed", { size: dimensions })
      : translate("mediaSpec.mergeOutput", { size: dimensions });
  }
  if (spec?.specsMixed === true) {
    return translate("mediaSpec.mixed");
  }
  return translate("mediaSpec.pair", recordingSpecLines(spec, translate, options));
}

/** 分列展示直接使用结构化字段，档名自身也可能含有分隔符。 */
export function recordingSpecLines(
  spec: MediaSpecInput | null | undefined,
  translate: MediaSpecTranslate,
  options: MediaSpecFormatOptions = {},
): { quality: string; resolution: string } {
  const dimensions = formatMediaDimensions(spec?.videoWidth, spec?.videoHeight);
  const cleanedQuality = stripQualityMediaSuffix(spec?.quality);
  const localizeQuality = options.localizeQuality ?? ((value: string) => value);
  const localizedQuality = cleanedQuality
    ? localizeQuality(cleanedQuality).trim() || cleanedQuality
    : null;
  return {
    quality: localizedQuality ?? translate("mediaSpec.qualityPending"),
    resolution: dimensions ?? translate("mediaSpec.resolutionPending"),
  };
}
