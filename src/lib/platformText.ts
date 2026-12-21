import i18n from "../i18n";

type Replacement = { source: string; key: string };

export type PlatformTextRuntime = {
  english: boolean;
  translate: (key: string) => string;
};

// 平台把画质名/提示/线路名当数据返回，值本身是中文；这里只做展示层本地化，
// 不改后端返回的原始值（线路匹配、录制参数仍然依赖它）。
const QUALITY_REPLACEMENTS: Replacement[] = [
  { source: "杜比全景声", key: "watch.qualityText.dolbyAtmos" },
  { source: "最高可用", key: "watch.qn.40000" },
  { source: "当前不可用", key: "watch.qualityUnavailable" },
  { source: "源码率", key: "watch.qualityText.sourceBitrate" },
  { source: "原画真彩", key: "watch.qualityText.originalTrueColor" },
  { source: "高码率", key: "watch.qualityText.highBitrate" },
  { source: "高帧率", key: "watch.qualityText.highFrameRate" },
  { source: "高帧数", key: "watch.qualityText.highFrameCount" },
  { source: "画质待确认", key: "watch.playback.qualityPending" },
  { source: "原画", key: "watch.qn.10000" },
  { source: "蓝光", key: "watch.qn.400" },
  { source: "超清", key: "watch.qn.250" },
  { source: "高清", key: "watch.qn.150" },
  { source: "流畅", key: "watch.qn.80" },
  { source: "极速", key: "watch.qn.79" },
  { source: "标清", key: "watch.qualityText.sd" },
  { source: "杜比", key: "watch.qn.30000" },
  { source: "自动", key: "watch.qn.auto" },
].sort((a, b) => b.source.length - a.source.length);

const LINE_REPLACEMENTS: Replacement[] = [
  { source: "默认线路", key: "watch.lineDefault" },
  { source: "阿里云", key: "watch.lineVendor.aliyun" },
  { source: "腾讯云", key: "watch.lineVendor.tencent" },
  { source: "华为云", key: "watch.lineVendor.huawei" },
  { source: "网宿", key: "watch.lineVendor.wangsu" },
  { source: "线路", key: "watch.line" },
].sort((a, b) => b.source.length - a.source.length);

// 中性占位：抖音缺少可信档名时后端会返回“画质”或“画质 {sdk_key}”，
// 未知档只展示待确认，不把内部 sdk_key 暴露给用户。
const NEUTRAL_QUALITY_EXACT = new Set(["画质待确认", "未知", "未知画质", "未知档"]);
const NEUTRAL_QUALITY_PREFIX =
  /^(\s*)(画质(?:\s+[^\s·（(]+)?|未知(?:画质|档)?)(?=\s*(?:·|$|[（(]))/;

function currentRuntime(): PlatformTextRuntime {
  const language = (i18n.resolvedLanguage ?? i18n.language ?? "").toLowerCase();
  return {
    english: language.startsWith("en"),
    translate: (key) => String(i18n.t(key)),
  };
}

function escapeRegExp(value: string) {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function replaceTerms(
  text: string,
  terms: Replacement[],
  translate: (key: string) => string,
) {
  if (!text) return text;
  const pattern = new RegExp(terms.map((term) => escapeRegExp(term.source)).join("|"), "g");
  return text.replace(pattern, (match: string, offset: number, whole: string) => {
    const term = terms.find((item) => item.source === match);
    if (!term) return match;
    const translated = translate(term.key);
    const nextIndex = offset + match.length;
    const next = whole.charAt(nextIndex);
    const nextIsTerm = terms.some((item) => whole.startsWith(item.source, nextIndex));
    // “蓝光30M” -> “Blu-ray 30M”，“原画2K60” -> “Original 2K60”：译文后直接跟数字/字母或另一个标签时补一个空格。
    return /[0-9A-Za-z]/.test(next) || nextIsTerm ? `${translated} ` : translated;
  });
}

function replaceNeutralQuality(text: string, pending: string) {
  const trimmed = text.trim();
  if (NEUTRAL_QUALITY_EXACT.has(trimmed)) {
    const start = text.indexOf(trimmed);
    return `${text.slice(0, start)}${pending}${text.slice(start + trimmed.length)}`;
  }
  return text.replace(NEUTRAL_QUALITY_PREFIX, (_match, lead: string) => `${lead}${pending}`);
}

function normalizeEnglishQualityText(text: string) {
  return text
    .replace(/\s*（\s*/g, " (")
    .replace(/\s*）\s*/g, ")")
    .replace(/\s*\(\s*/g, " (")
    .replace(/\s*\)\s*/g, ")")
    .replace(/\s*·\s*/g, " · ")
    .replace(/ {2,}/g, " ")
    .trim();
}

/** 展示用画质名的纯函数实现：由调用方提供语言与翻译函数，便于单测和无 i18n 单例场景复用。 */
export function localizeQualityText(
  value: string | null | undefined,
  runtime: PlatformTextRuntime,
) {
  const text = value ?? "";
  if (!text) return "";
  const pending = runtime.translate("watch.playback.qualityPending");
  const neutralized = replaceNeutralQuality(text, pending);
  if (!runtime.english) return neutralized;
  let out = replaceTerms(neutralized, QUALITY_REPLACEMENTS, runtime.translate);
  out = out.replace(/(\d+)\s*帧/g, "$1fps");
  return normalizeEnglishQualityText(out);
}

function stripQualityTags(text: string) {
  let out = text.trim();
  while (out) {
    const next = out.replace(/\s*[（(][^（）()]*[）)]\s*$/, "").trimEnd();
    if (next === out) break;
    if (!next) break;
    out = next;
  }
  return out || text.trim();
}

/** 无附加标签的展示短名（后端 shortLabel 缺失时的前端兜底）；未知占位仍走中性待确认。 */
export function localizeQualityShortText(
  value: string | null | undefined,
  runtime: PlatformTextRuntime,
) {
  const text = value ?? "";
  if (!text.trim()) return "";
  return localizeQualityText(stripQualityTags(text), runtime);
}

export function localizeLineText(
  value: string | null | undefined,
  runtime: PlatformTextRuntime,
) {
  const text = value ?? "";
  if (!text || !runtime.english) return text;
  return replaceTerms(text, LINE_REPLACEMENTS, runtime.translate);
}

export function localizeUnavailableQualityHint(
  label: string | null | undefined,
  hint: string | null | undefined,
  unavailableLabel: string,
  runtime: PlatformTextRuntime,
) {
  const labelText = localizeQualityText(label, runtime);
  let hintText = localizeQualityText(hint, runtime);
  if (hintText.includes(unavailableLabel)) return hintText;
  if (hintText === labelText) hintText = "";
  else if (labelText && hintText.startsWith(`${labelText} · `)) {
    hintText = hintText.slice(labelText.length + 3);
  }
  return hintText ? `${hintText} · ${unavailableLabel}` : unavailableLabel;
}

/** 展示用画质名/提示：英文界面把平台中文名映射成 i18n 文案，中文界面保留平台原名（未知档转中性待确认）。 */
export function qualityText(value: string | null | undefined) {
  return localizeQualityText(value, currentRuntime());
}

/** 展示用画质短名：省略“高帧率”等括号标签，仅用于窄格兜底，完整档名仍应使用 qualityText。 */
export function qualityShortText(value: string | null | undefined) {
  return localizeQualityShortText(value, currentRuntime());
}

/** 未知档的中性占位文案（画质待确认 / Quality pending）。 */
export function qualityPendingText() {
  return currentRuntime().translate("watch.playback.qualityPending");
}

/** 展示用线路名：保留原始 value 用于匹配，只在 label/hint 上做本地化。 */
export function lineText(value: string | null | undefined) {
  return localizeLineText(value, currentRuntime());
}

/** 给不可用画质的 hint 补“当前不可用”，并去掉与画质名重复的前缀。 */
export function unavailableQualityHint(
  label: string | null | undefined,
  hint: string | null | undefined,
  unavailableLabel: string,
) {
  return localizeUnavailableQualityHint(label, hint, unavailableLabel, currentRuntime());
}
