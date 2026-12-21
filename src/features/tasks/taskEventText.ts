// 291 任务事件的展示层本地化：后端持久化的是标准格式中文，界面按当前语言显示。
// 只识别约定语法；任何未完整匹配的旧消息或新句子都原样返回，绝不半翻译。

export type TaskMessageTranslate = (
  key: string,
  params?: Record<string, string>,
) => string;

export type TaskMessageKind = "repair" | "progress" | "plain";

export interface TaskMessageDisplay {
  kind: TaskMessageKind;
  /** 完整展示文本（纯文本，调用方直接作为文本节点渲染）。 */
  text: string;
  /** 展示行：修复结果将正文与位置拆行，其余为单行。 */
  lines: string[];
  /** 已本地化的位置行；没有位置时为 null。 */
  location: string | null;
}

const REPAIR_PREFIX = "录像已保存。";
const LOCATION_PREFIX = "位置：";
const CHECKING_PROGRESS = /^正在检查录像，第[ \t]*(\d+)[ \t]*\/[ \t]*(\d+)[ \t]*个分片$/;

type CountSentenceId =
  | "fixed"
  | "danmaku"
  | "danmakuUnverified"
  | "unsafe"
  | "retainedChat"
  | "retainedOverlap"
  | "retainedCut"
  | "retainedUnclassified";
type PlainSentenceId = "partialCheck" | "autoIncomplete" | "resumeIncomplete";

const COUNT_SENTENCES: ReadonlyArray<{ id: CountSentenceId; pattern: RegExp }> = [
  { id: "fixed", pattern: /^已修复[ \t]*(\d+)[ \t]*处重复画面和声音，保留原画质。/ },
  { id: "danmaku", pattern: /^有[ \t]*(\d+)[ \t]*处因弹幕时间无法确认，保留了重复内容。/ },
  { id: "danmakuUnverified", pattern: /^有[ \t]*(\d+)[ \t]*处未能核对弹幕归档，保留了重复内容。/ },
  { id: "unsafe", pattern: /^有[ \t]*(\d+)[ \t]*处无法安全修复，保留了重复内容。/ },
  { id: "retainedChat", pattern: /^因保留独有弹幕，[ \t]*(\d+)[ \t]*处重复内容未裁剪，回放时可能重复。/ },
  { id: "retainedOverlap", pattern: /^(\d+)[ \t]*处交界无法确认是否重复，已保留全部内容。/ },
  { id: "retainedCut", pattern: /^(\d+)[ \t]*处无法确认安全切点，已保留全部内容。/ },
  { id: "retainedUnclassified", pattern: /^有[ \t]*(\d+)[ \t]*处交界无法安全去重，已保留全部内容，回放时可能重复。/ },
];

const PLAIN_SENTENCES: ReadonlyArray<{ id: PlainSentenceId; literal: string }> = [
  { id: "partialCheck", literal: "部分分片未能完成检查，已保留原内容。" },
  { id: "autoIncomplete", literal: "自动修复未完成，部分画面和声音可能重复。" },
  { id: "resumeIncomplete", literal: "续录去重未完成，断流附近可能出现重复画面和声音。" },
];

type ParsedSentence =
  | { id: CountSentenceId; count: string }
  | { id: PlainSentenceId };

interface ParsedRepair {
  sentences: ParsedSentence[];
  locations: string | null;
}

function isEnglish(lang: string | null | undefined): boolean {
  return (lang ?? "").trim().toLowerCase().startsWith("en");
}

function isOne(count: string): boolean {
  return /^0*1$/.test(count);
}

function parseRepairMessage(trimmed: string): ParsedRepair | null {
  if (!trimmed.startsWith(REPAIR_PREFIX)) return null;
  let rest = trimmed.slice(REPAIR_PREFIX.length);
  const sentences: ParsedSentence[] = [];
  const seen = new Set<string>();
  while (rest.length > 0 && !rest.startsWith(LOCATION_PREFIX)) {
    let matched = false;
    for (const sentence of COUNT_SENTENCES) {
      const match = sentence.pattern.exec(rest);
      if (!match) continue;
      // 同一句重复出现多半不是约定模板，宁可原样保留也不猜测。
      if (seen.has(sentence.id)) return null;
      seen.add(sentence.id);
      sentences.push({ id: sentence.id, count: match[1] });
      rest = rest.slice(match[0].length);
      matched = true;
      break;
    }
    if (matched) continue;
    for (const sentence of PLAIN_SENTENCES) {
      if (!rest.startsWith(sentence.literal)) continue;
      if (seen.has(sentence.id)) return null;
      seen.add(sentence.id);
      sentences.push({ id: sentence.id });
      rest = rest.slice(sentence.literal.length);
      matched = true;
      break;
    }
    if (!matched) return null;
  }
  let locations: string | null = null;
  if (rest.startsWith(LOCATION_PREFIX)) {
    const raw = rest.slice(LOCATION_PREFIX.length).trim();
    if (!raw) return null;
    locations = raw;
    rest = "";
  }
  if (rest.length > 0) return null;
  // 至少要有结果说明或位置；只有前缀的消息不是标准 291 结果，按旧消息原样保留。
  if (sentences.length === 0 && locations === null) return null;
  return { sentences, locations };
}

function translateSentence(sentence: ParsedSentence, translate: TaskMessageTranslate): string {
  switch (sentence.id) {
    case "fixed":
      return isOne(sentence.count)
        ? translate("tasks.repair.fixedOne", { count: sentence.count })
        : translate("tasks.repair.fixedMany", { count: sentence.count });
    case "danmaku":
      return isOne(sentence.count)
        ? translate("tasks.repair.danmakuOne", { count: sentence.count })
        : translate("tasks.repair.danmakuMany", { count: sentence.count });
    case "danmakuUnverified":
      return isOne(sentence.count)
        ? translate("tasks.repair.danmakuUnverifiedOne", { count: sentence.count })
        : translate("tasks.repair.danmakuUnverifiedMany", { count: sentence.count });
    case "unsafe":
      return isOne(sentence.count)
        ? translate("tasks.repair.unsafeOne", { count: sentence.count })
        : translate("tasks.repair.unsafeMany", { count: sentence.count });
    case "retainedChat":
      return isOne(sentence.count)
        ? translate("tasks.repair.retainedChatOne", { count: sentence.count })
        : translate("tasks.repair.retainedChatMany", { count: sentence.count });
    case "retainedOverlap":
      return isOne(sentence.count)
        ? translate("tasks.repair.retainedOverlapOne", { count: sentence.count })
        : translate("tasks.repair.retainedOverlapMany", { count: sentence.count });
    case "retainedCut":
      return isOne(sentence.count)
        ? translate("tasks.repair.retainedCutOne", { count: sentence.count })
        : translate("tasks.repair.retainedCutMany", { count: sentence.count });
    case "retainedUnclassified":
      return isOne(sentence.count)
        ? translate("tasks.repair.retainedUnclassifiedOne", { count: sentence.count })
        : translate("tasks.repair.retainedUnclassifiedMany", { count: sentence.count });
    case "partialCheck":
      return translate("tasks.repair.partialCheck");
    case "autoIncomplete":
      return translate("tasks.repair.autoIncomplete");
    case "resumeIncomplete":
      return translate("tasks.repair.resumeIncomplete");
  }
}

/// 中文句间不加空格；英文按英文句号后跟一个空格拼接，不依赖额外语言参数。
function joinParts(parts: string[]): string {
  return parts.reduce((joined, part) => {
    if (!joined) return part;
    return joined + (joined.endsWith("。") ? "" : " ") + part;
  }, "");
}

function formatLocations(raw: string, lang: string | null | undefined): string {
  if (!isEnglish(lang)) return raw;
  const items = raw
    .split("、")
    .map((item) => item.trim())
    .filter(Boolean);
  return items.length > 0 ? items.join(", ") : raw;
}

function formatRepair(
  parsed: ParsedRepair,
  translate: TaskMessageTranslate,
  lang: string | null | undefined,
): TaskMessageDisplay {
  const body = joinParts([
    translate("tasks.repair.saved"),
    ...parsed.sentences.map((sentence) => translateSentence(sentence, translate)),
  ]);
  let location: string | null = null;
  if (parsed.locations !== null) {
    location = translate("tasks.repair.location", {
      locations: formatLocations(parsed.locations, lang),
    });
  }
  const text = location ? joinParts([body, location]) : body;
  return {
    kind: "repair",
    text,
    lines: location ? [body, location] : [body],
    location,
  };
}

function formatProgress(
  trimmed: string,
  translate: TaskMessageTranslate,
): TaskMessageDisplay | null {
  const match = CHECKING_PROGRESS.exec(trimmed);
  if (!match) return null;
  const text = translate("tasks.repair.checkingProgress", {
    current: match[1],
    total: match[2],
  });
  return { kind: "progress", text, lines: [text], location: null };
}

function plainMessage(message: string): TaskMessageDisplay {
  return { kind: "plain", text: message, lines: [message], location: null };
}

/**
 * 将任务事件消息转成当前语言的纯文本展示结构。
 * - 291 标准修复结果、检查进度：完整匹配后按 i18n 文案重排，绝不解析 HTML。
 * - 旧消息、其他消息或语法不完整的消息：原样返回，不丢字也不半翻译。
 */
export function formatTaskMessage(
  message: string | null | undefined,
  translate: TaskMessageTranslate,
  lang?: string | null,
): TaskMessageDisplay | null {
  if (message == null) return null;
  const trimmed = message.trim();
  if (trimmed.startsWith(REPAIR_PREFIX)) {
    const parsed = parseRepairMessage(trimmed);
    if (parsed) return formatRepair(parsed, translate, lang);
    return plainMessage(message);
  }
  const progress = formatProgress(trimmed, translate);
  if (progress) return progress;
  return plainMessage(message);
}

/** 单行场景使用：返回本地化后的完整文本；未匹配的消息原样返回。 */
export function localizeTaskMessage(
  message: string | null | undefined,
  translate: TaskMessageTranslate,
  lang?: string | null,
): string | null {
  if (message == null) return null;
  return formatTaskMessage(message, translate, lang)?.text ?? message;
}
