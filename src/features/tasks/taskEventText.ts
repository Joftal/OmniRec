// 291 任务事件的展示层本地化：后端持久化的是标准格式中文，界面按当前语言显示。
// 只识别约定语法；任何未完整匹配的旧消息或新句子都原样返回（仅脱敏凭据/堆栈/签名 URL），绝不半翻译。

import {
  classifySystemIoError,
  describeError,
  parsePublishedUnregistered,
  sanitizeDisplayText,
} from "../../lib/describeError.ts";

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
  const safe = sanitizeDisplayText(message);
  return { kind: "plain", text: safe, lines: [safe], location: null };
}

export type TaskFailureSurface = "pending" | "history" | "drawer" | "media" | "dialog" | "event";

export type TaskFailureContext = {
  action?: string | null;
  retryAllowed?: boolean;
  retryLabel?: string | null;
  taskKind?: string | null;
  /** 仅用于辅助判别 post 模式（如 convert/custom），绝不当作故障文本显示。 */
  postMode?: string | null;
  incidentCode?: string | null;
  hasRun?: boolean;
  surface?: TaskFailureSurface;
};

export interface TaskFailureDisplay {
  kind: "failure" | "plain";
  summary: string;
  actionHint: string | null;
  /** 脱敏后的原始文本，仅供详情/诊断与检索使用，不直接用作主提示。 */
  diagnostic: string | null;
  fullText: string;
}

type FailureLabelId =
  | "remux"
  | "customPost"
  | "post"
  | "burn"
  | "merge"
  | "finalize"
  | "record"
  | "sourceValidate"
  | "outputValidate"
  | "outputCommit"
  | "probe"
  | "subtitle"
  | "burnDir"
  | "startFfmpeg"
  | "waitFfmpeg";

type FailureCauseId =
  | "published_burn_unregistered"
  | "published_post_unregistered"
  | "published_merge_unregistered"
  | "published_unregistered"
  | "disk_full"
  | "libass_missing"
  | "ffprobe_missing"
  | "ffmpeg_missing"
  | "audio_not_aac"
  | "no_video"
  | "read_permission"
  | "write_permission"
  | "permission"
  | "source_missing"
  | "output_missing"
  | "path_missing"
  | "broken_pipe"
  | "file_busy"
  | "io_device"
  | "dir_unavailable"
  | "manifest_corrupt"
  | "manifest_unreadable"
  | "empty_recording"
  | "zero_byte_source"
  | "network_denied"
  | "capture_exit"
  | "capture_stalled"
  | "frequent_disconnect"
  | "retry_exhausted"
  | "timeout"
  | "encoder_unavailable"
  | "unrecognized_media"
  | "no_output"
  | "source_validate_failed"
  | "output_validate_failed"
  | "commit_failed"
  | "merge_failed"
  | "ffmpeg_failed";

const FAILURE_IMPACT_KEYS: Record<FailureLabelId, string> = {
  remux: "tasks.failure.impactRemux",
  customPost: "tasks.failure.impactCustomPost",
  post: "tasks.failure.impactPost",
  burn: "tasks.failure.impactBurn",
  merge: "tasks.failure.impactMerge",
  finalize: "tasks.failure.impactFinalize",
  record: "tasks.failure.impactRecord",
  sourceValidate: "tasks.failure.impactSourceValidate",
  outputValidate: "tasks.failure.impactOutputValidate",
  outputCommit: "tasks.failure.impactOutputCommit",
  probe: "tasks.failure.impactProbe",
  subtitle: "tasks.failure.impactSubtitle",
  burnDir: "tasks.failure.impactBurnDir",
  startFfmpeg: "tasks.failure.impactStartFfmpeg",
  waitFfmpeg: "tasks.failure.impactWaitFfmpeg",
};

const FAILURE_CAUSE_KEYS: Record<FailureCauseId, { cause: string; fix: string }> = {
  published_burn_unregistered: { cause: "tasks.failure.causePublishedBurn", fix: "tasks.failure.fixPublishedBurn" },
  published_post_unregistered: { cause: "tasks.failure.causePublishedPost", fix: "tasks.failure.fixPublishedPost" },
  published_merge_unregistered: { cause: "tasks.failure.causePublishedMerge", fix: "tasks.failure.fixPublishedMerge" },
  published_unregistered: { cause: "tasks.failure.causePublishedGeneric", fix: "tasks.failure.fixPublishedGeneric" },
  disk_full: { cause: "tasks.failure.causeDiskFull", fix: "tasks.failure.fixDiskFull" },
  libass_missing: { cause: "tasks.failure.causeLibassMissing", fix: "tasks.failure.fixLibassMissing" },
  ffprobe_missing: { cause: "tasks.failure.causeFfprobeMissing", fix: "tasks.failure.fixFfprobeMissing" },
  ffmpeg_missing: { cause: "tasks.failure.causeFfmpegMissing", fix: "tasks.failure.fixFfmpegMissing" },
  audio_not_aac: { cause: "tasks.failure.causeAudioNotAac", fix: "tasks.failure.fixAudioNotAac" },
  no_video: { cause: "tasks.failure.causeNoVideo", fix: "tasks.failure.fixNoVideo" },
  read_permission: { cause: "tasks.failure.causeReadPermission", fix: "tasks.failure.fixReadPermission" },
  write_permission: { cause: "tasks.failure.causeWritePermission", fix: "tasks.failure.fixWritePermission" },
  permission: { cause: "tasks.failure.causePermission", fix: "tasks.failure.fixPermission" },
  source_missing: { cause: "tasks.failure.causeSourceMissing", fix: "tasks.failure.fixSourceMissing" },
  output_missing: { cause: "tasks.failure.causeOutputMissing", fix: "tasks.failure.fixOutputMissing" },
  path_missing: { cause: "tasks.failure.causePathMissing", fix: "tasks.failure.fixPathMissing" },
  broken_pipe: { cause: "tasks.failure.causeBrokenPipe", fix: "tasks.failure.fixBrokenPipe" },
  file_busy: { cause: "tasks.failure.causeFileBusy", fix: "tasks.failure.fixFileBusy" },
  io_device: { cause: "tasks.failure.causeIoDevice", fix: "tasks.failure.fixIoDevice" },
  dir_unavailable: { cause: "tasks.failure.causeDirUnavailable", fix: "tasks.failure.fixDirUnavailable" },
  manifest_corrupt: { cause: "tasks.failure.causeManifestCorrupt", fix: "tasks.failure.fixManifestCorrupt" },
  manifest_unreadable: { cause: "tasks.failure.causeManifestUnreadable", fix: "tasks.failure.fixManifestUnreadable" },
  empty_recording: { cause: "tasks.failure.causeEmptyRecording", fix: "tasks.failure.fixEmptyRecording" },
  zero_byte_source: { cause: "tasks.failure.causeZeroByteSource", fix: "tasks.failure.fixZeroByteSource" },
  network_denied: { cause: "tasks.failure.causeNetworkDenied", fix: "tasks.failure.fixNetworkDenied" },
  capture_exit: { cause: "tasks.failure.causeCaptureExit", fix: "tasks.failure.fixCaptureExit" },
  capture_stalled: { cause: "tasks.failure.causeCaptureStalled", fix: "tasks.failure.fixFrequentDisconnect" },
  frequent_disconnect: { cause: "tasks.failure.causeFrequentDisconnect", fix: "tasks.failure.fixFrequentDisconnect" },
  retry_exhausted: { cause: "tasks.failure.causeRetryExhausted", fix: "tasks.failure.fixRetryExhausted" },
  timeout: { cause: "tasks.failure.causeTimeout", fix: "tasks.failure.fixTimeout" },
  encoder_unavailable: { cause: "tasks.failure.causeEncoderUnavailable", fix: "tasks.failure.fixEncoderUnavailable" },
  unrecognized_media: { cause: "tasks.failure.causeUnrecognizedMedia", fix: "tasks.failure.fixUnrecognizedMedia" },
  no_output: { cause: "tasks.failure.causeNoOutput", fix: "tasks.failure.fixNoOutput" },
  source_validate_failed: { cause: "tasks.failure.causeSourceValidateFailed", fix: "tasks.failure.fixSourceValidateFailed" },
  output_validate_failed: { cause: "tasks.failure.causeOutputValidateFailed", fix: "tasks.failure.fixOutputValidateFailed" },
  commit_failed: { cause: "tasks.failure.causeCommitFailed", fix: "tasks.failure.fixCommitFailed" },
  merge_failed: { cause: "tasks.failure.causeMergeFailed", fix: "tasks.failure.fixMergeFailed" },
  ffmpeg_failed: { cause: "tasks.failure.causeFfmpegFailed", fix: "tasks.failure.fixFfmpegFailed" },
};

const NON_RETRYABLE_CAUSES = new Set<FailureCauseId>([
  "no_video",
  "manifest_corrupt",
  "empty_recording",
  "zero_byte_source",
]);

const CAUSE_ALREADY_IN_LABEL = new Set<string>([
  "sourceValidate:source_validate_failed",
  "outputValidate:output_validate_failed",
  "outputCommit:commit_failed",
  "merge:merge_failed",
  "burnDir:dir_unavailable",
  "startFfmpeg:ffmpeg_failed",
  "waitFfmpeg:ffmpeg_failed",
]);

const STANDALONE_CAUSES = new Set<FailureCauseId>([
  "published_burn_unregistered",
  "published_post_unregistered",
  "published_merge_unregistered",
  "published_unregistered",
  "empty_recording",
  "zero_byte_source",
  "no_video",
]);

const INTERRUPTED_RECORD_CAUSES = new Set<FailureCauseId>([
  "capture_exit",
  "capture_stalled",
  "disk_full",
  "dir_unavailable",
  "network_denied",
  "frequent_disconnect",
  "retry_exhausted",
]);

const LEGACY_TECHNICAL_PREFIXES = [
  "ffmpeg failed:",
  "io error:",
  "i/o error:",
  "path is not accessible:",
  "database error:",
  "internal error:",
];

const OPERATION_PREFIXES: ReadonlyArray<{
  prefix: string;
  label: FailureLabelId;
  modifier?: "timeout" | "unexpectedExit";
}> = [
  { prefix: "自定义后处理失败：", label: "customPost" },
  { prefix: "自定义后处理失败:", label: "customPost" },
  { prefix: "Custom post-processing failed:", label: "customPost" },
  { prefix: "Custom post-process failed:", label: "customPost" },
  { prefix: "自定义后处理超时", label: "customPost", modifier: "timeout" },
  { prefix: "Custom post-processing timed out", label: "customPost", modifier: "timeout" },
  { prefix: "自定义后处理意外结束", label: "customPost", modifier: "unexpectedExit" },
  { prefix: "Custom post-processing stopped unexpectedly", label: "customPost", modifier: "unexpectedExit" },
  { prefix: "转封装失败：", label: "remux" },
  { prefix: "转封装失败:", label: "remux" },
  { prefix: "Remux failed:", label: "remux" },
  { prefix: "Transcoding failed:", label: "remux" },
  { prefix: "转封装超时", label: "remux", modifier: "timeout" },
  { prefix: "Remux timed out", label: "remux", modifier: "timeout" },
  { prefix: "转封装意外结束", label: "remux", modifier: "unexpectedExit" },
  { prefix: "Remux stopped unexpectedly", label: "remux", modifier: "unexpectedExit" },
  { prefix: "后处理失败：", label: "post" },
  { prefix: "后处理失败:", label: "post" },
  { prefix: "Post-processing failed:", label: "post" },
  { prefix: "后处理超时", label: "post", modifier: "timeout" },
  { prefix: "Post-processing timed out", label: "post", modifier: "timeout" },
  { prefix: "后处理意外结束", label: "post", modifier: "unexpectedExit" },
  { prefix: "Post-processing stopped unexpectedly", label: "post", modifier: "unexpectedExit" },
  { prefix: "弹幕烧录失败：", label: "burn" },
  { prefix: "弹幕烧录失败:", label: "burn" },
  { prefix: "Danmaku burn-in failed:", label: "burn" },
  { prefix: "弹幕烧录超时", label: "burn", modifier: "timeout" },
  { prefix: "Danmaku burn-in timed out", label: "burn", modifier: "timeout" },
  { prefix: "弹幕烧录意外结束", label: "burn", modifier: "unexpectedExit" },
  { prefix: "Danmaku burn-in stopped unexpectedly", label: "burn", modifier: "unexpectedExit" },
  { prefix: "合并失败：", label: "merge" },
  { prefix: "合并失败:", label: "merge" },
  { prefix: "Merge failed:", label: "merge" },
  { prefix: "合并超时", label: "merge", modifier: "timeout" },
  { prefix: "Merge timed out", label: "merge", modifier: "timeout" },
  { prefix: "合并意外结束", label: "merge", modifier: "unexpectedExit" },
  { prefix: "Merge stopped unexpectedly", label: "merge", modifier: "unexpectedExit" },
  { prefix: "源封装校验失败：", label: "sourceValidate" },
  { prefix: "Source container validation failed:", label: "sourceValidate" },
  { prefix: "产物校验失败：", label: "outputValidate" },
  { prefix: "Output validation failed:", label: "outputValidate" },
  { prefix: "产物落盘失败：", label: "outputCommit" },
  { prefix: "Failed to save the output:", label: "outputCommit" },
  { prefix: "读取源文件媒体信息失败：", label: "probe" },
  { prefix: "Failed to read source media information:", label: "probe" },
  { prefix: "生成烧录字幕任务失败：", label: "subtitle" },
  { prefix: "生成烧录字幕失败：", label: "subtitle" },
  { prefix: "Failed to generate burn-in subtitles:", label: "subtitle" },
  { prefix: "烧录输出目录不可用：", label: "burnDir" },
  { prefix: "The burn-in output folder is unavailable:", label: "burnDir" },
  { prefix: "启动 ffmpeg 失败：", label: "startFfmpeg" },
  { prefix: "Failed to start FFmpeg:", label: "startFfmpeg" },
  { prefix: "等待 ffmpeg 退出失败：", label: "waitFfmpeg" },
  { prefix: "Failed while waiting for FFmpeg:", label: "waitFfmpeg" },
];

const EXACT_FAILURE_LABELS: ReadonlyArray<{ text: string; label: FailureLabelId }> = [
  { text: "转封装失败", label: "remux" },
  { text: "Remux failed.", label: "remux" },
  { text: "Transcoding failed.", label: "remux" },
  { text: "后处理未完成", label: "post" },
  { text: "Post-processing did not finish.", label: "post" },
  { text: "弹幕烧录失败", label: "burn" },
  { text: "Danmaku burn-in failed.", label: "burn" },
  { text: "合并失败", label: "merge" },
  { text: "收尾失败", label: "finalize" },
  { text: "录制失败", label: "record" },
];

function stripLegacyTechnicalPrefixes(text: string): string {
  let current = text.trim();
  let stripped = true;
  while (stripped) {
    stripped = false;
    const lower = current.toLowerCase();
    for (const prefix of LEGACY_TECHNICAL_PREFIXES) {
      if (lower.startsWith(prefix)) {
        current = current.slice(prefix.length).trim();
        stripped = true;
        break;
      }
    }
  }
  return current;
}

function stripNoiseAnnotations(text: string): string {
  return text
    .replace(/[（(]\s*(?:可重试|不可重试|验收样本|模拟样本|retryable|non-retryable|acceptance sample)\s*[）)]/gi, "")
    .trim();
}

function labelFromTaskKind(
  taskKind: string | null | undefined,
  incidentCode: string | null | undefined,
  postMode?: string | null,
): FailureLabelId | null {
  const kind = (taskKind ?? "").trim().toLowerCase();
  const mode = (postMode ?? "").trim().toLowerCase();
  if (kind === "post") {
    if (mode === "convert") return "remux";
    if (mode === "custom") return "customPost";
    return "post";
  }
  if (kind === "burn") return "burn";
  if (kind === "finalize") return "finalize";
  if (kind === "remux") return "remux";
  if (kind === "danmaku") return "subtitle";
  if (kind === "merge") return "merge";
  if (kind === "record") return "record";
  if (incidentCode === "record_failed") return "record";
  return null;
}

function parseOperationPrefix(text: string): {
  label: FailureLabelId | null;
  modifier?: "timeout" | "unexpectedExit";
  rest: string;
} {
  for (const entry of EXACT_FAILURE_LABELS) {
    if (text === entry.text) return { label: entry.label, rest: "" };
  }
  const lower = text.toLowerCase();
  for (const entry of OPERATION_PREFIXES) {
    if (lower.startsWith(entry.prefix.toLowerCase())) {
      const rest = text.slice(entry.prefix.length).trim();
      return { label: entry.label, modifier: entry.modifier, rest };
    }
  }
  return { label: null, rest: text };
}

// 通知送达前可能已经切换语言。只归一化采集器明确给出的原因，保留其它详细信息。
function captureCause(text: string) {
  if (/^ffmpeg (?:异常退出：|exited unexpectedly:)/i.test(text)) return "capture_exit";
  if (text === "直播流长时间没有数据" || text === "The live stream stopped sending data.") return "capture_stalled";
  if (text === "直播平台暂时拒绝访问，录制已中断。" ||
      text === "The streaming platform temporarily denied access. Recording was interrupted.") return "network_denied";
  if (text === "录制没有产生任何数据" || text === "The recording did not produce any data.") return "empty_recording";
  return null;
}

export function recordingNoticeDetail(text: string, translate: TaskMessageTranslate) {
  const cause = captureCause(text);
  return (cause ? translate(FAILURE_CAUSE_KEYS[cause].cause) : text).replace(/[。.]+$/u, "");
}

function detectFailureCause(
  raw: string,
  rest: string,
  effectiveLabel: FailureLabelId | null,
  modifier?: "timeout" | "unexpectedExit",
): FailureCauseId | null {
  // 0. 优先识别“成品已保存但尚未加入媒体库”，绝不与未写入/磁盘/权限失败混淆。
  const published = parsePublishedUnregistered(raw);
  if (published) {
    if (published.kind === "burn") return "published_burn_unregistered";
    if (published.kind === "post") return "published_post_unregistered";
    if (published.kind === "merge") return "published_merge_unregistered";
    return "published_unregistered";
  }
  if (modifier === "timeout") return "timeout";
  if (effectiveLabel === "record") {
    const capture = captureCause(raw);
    if (capture) return capture;
  }
  const text = stripNoiseAnnotations(rest || raw).toLowerCase();
  if (!text) return null;

  // 1. 磁盘、清单与跨平台安全的系统/IO 错误优先于组件词，避免被版本横幅或编号前缀误导。
  const ioKind = classifySystemIoError(text);
  if (ioKind === "disk_full") {
    return "disk_full";
  }
  if (
    text.includes("收尾清单损坏") ||
    text.includes("烧录登记单损坏") ||
    text.includes("manifest is corrupted") ||
    text.includes("receipt is corrupted")
  ) {
    return "manifest_corrupt";
  }
  if (
    text.includes("暂时无法读取收尾清单") ||
    text.includes("finalize manifest cannot be read")
  ) {
    return "manifest_unreadable";
  }
  if (ioKind === "write_permission" || ioKind === "read_only") {
    return "write_permission";
  }
  if (ioKind === "read_permission") {
    return "read_permission";
  }
  if (ioKind === "permission") {
    // 旧记录只有系统错误和 ASS 临时文件名。读取原始弹幕失败时不能归咎于输出目录。
    if (effectiveLabel === "subtitle" && /[\\/]\.omnirec-ass-/.test(text)) return "write_permission";
    if (effectiveLabel === "outputCommit" || effectiveLabel === "burnDir") return "write_permission";
    if (effectiveLabel === "probe" || effectiveLabel === "sourceValidate") return "read_permission";
    return "permission";
  }
  if (ioKind === "broken_pipe") return "broken_pipe";
  if (ioKind === "file_busy") return "file_busy";
  if (ioKind === "io_device") return "io_device";

  // 2. 缺失滤镜/工具：只匹配明确缺失表达，绝不匹配 bare "libass" 版本输出。
  if (
    text.includes("缺少 ass/libass") ||
    text.includes("缺少 libass") ||
    text.includes("缺少ass") ||
    text.includes("未编译 libass") ||
    text.includes("lacks the ass/libass") ||
    text.includes("lacks libass") ||
    text.includes("does not include libass") ||
    text.includes("without libass") ||
    text.includes("libass missing") ||
    text.includes("libass unavailable") ||
    text.includes("no_libass") ||
    /no such filter[: ]+['"]?(?:ass|subtitles)['"]?/.test(text) ||
    /filter ['"]?(?:ass|subtitles)['"]? not found/.test(text)
  ) {
    return "libass_missing";
  }
  if (
    text.includes("未找到 ffprobe") ||
    text.includes("需要 ffprobe") ||
    text.includes("ffprobe was not found") ||
    text.includes("ffprobe not found")
  ) {
    return "ffprobe_missing";
  }
  if (
    text.includes("未找到 ffmpeg") ||
    text.includes("ffmpeg not found") ||
    text.includes("ffmpeg was not found") ||
    text.includes("program not found") ||
    text.includes("ffmpeg binary not found")
  ) {
    return "ffmpeg_missing";
  }
  if (
    text.includes("源音频不是 aac") ||
    text.includes("only aac audio can be copied") ||
    text.includes("audio is not aac")
  ) {
    return "audio_not_aac";
  }
  if (
    text.includes("没有视频流") ||
    text.includes("has no video stream") ||
    text.includes("no video stream")
  ) {
    return "no_video";
  }
  if (
    text.includes("录制没有产生任何数据") ||
    text.includes("空片段未产生有效媒体数据") ||
    text.includes("did not produce any data") ||
    text.includes("zero-byte source") ||
    text.includes("zero byte source")
  ) {
    return effectiveLabel === "record" || effectiveLabel === "finalize"
      ? "empty_recording"
      : "zero_byte_source";
  }
  if (
    text.includes("录制目录不可访问") ||
    text.includes("recording folder is unavailable")
  ) {
    return "dir_unavailable";
  }
  const hasOutputHint =
    effectiveLabel === "outputCommit" ||
    effectiveLabel === "burnDir" ||
    text.includes("error opening output") ||
    text.includes("failed to open output") ||
    text.includes("output file") ||
    text.includes("输出文件") ||
    text.includes("目标文件") ||
    text.includes("保存目录");
  const hasSourceHint =
    text.includes("源文件不存在") ||
    text.includes("源封装文件已不存在") ||
    text.includes("录像文件已不存在") ||
    text.includes("输入文件无法打开") ||
    text.includes("原始分片缺失") ||
    text.includes("error opening input") ||
    text.includes("input file") ||
    text.includes("source file") ||
    text.includes("original segments are missing") ||
    text.includes("no source file available");
  if (ioKind === "not_found" || text.includes("文件已不存在")) {
    if (hasOutputHint && !hasSourceHint) return "output_missing";
    if (hasSourceHint && !hasOutputHint) return "source_missing";
    return "path_missing";
  }
  if (hasSourceHint) {
    return "source_missing";
  }
  if (
    text.includes("直播平台暂时拒绝访问") ||
    text.includes("platform temporarily denied access")
  ) {
    return "network_denied";
  }
  if (
    text.includes("直播连接频繁中断") ||
    text.includes("stream disconnected frequently")
  ) {
    return "frequent_disconnect";
  }
  if (
    text.includes("连续续录次数已用尽") ||
    text.includes("recording retry limit reached")
  ) {
    return "retry_exhausted";
  }
  if (text.includes("超时") || text.includes("timed out")) {
    return "timeout";
  }
  if (
    text.includes("编码器不可用") ||
    text.includes("unknown encoder") ||
    text.includes("encoder not found") ||
    text.includes("encoder is unavailable")
  ) {
    return "encoder_unavailable";
  }
  if (
    text.includes("输入容器或编码无法识别") ||
    text.includes("无法读取媒体信息") ||
    text.includes("容器无法读取") ||
    text.includes("没有可用的音视频流") ||
    text.includes("invalid data found") ||
    text.includes("could not find codec parameters") ||
    text.includes("moov atom not found") ||
    text.includes("unrecognized input container")
  ) {
    return "unrecognized_media";
  }
  if (
    text.includes("没有生成输出文件") ||
    text.includes("未生成输出文件") ||
    text.includes("没有生成有效的音视频流") ||
    text.includes("合并输出为空") ||
    text.includes("output file is empty") ||
    text.includes("no output file") ||
    text.includes("does not contain any stream")
  ) {
    return "no_output";
  }
  if (effectiveLabel === "sourceValidate") {
    return "source_validate_failed";
  }
  if (
    effectiveLabel === "outputValidate" ||
    text.includes("输出校验未通过") ||
    text.includes("校验失败")
  ) {
    return "output_validate_failed";
  }
  if (effectiveLabel === "outputCommit") {
    return "commit_failed";
  }
  if (text.includes("分片合并失败")) {
    return "merge_failed";
  }
  if (
    effectiveLabel === "startFfmpeg" ||
    effectiveLabel === "waitFfmpeg" ||
    text.includes("ffmpeg 执行失败") ||
    text.includes("ffmpeg exited")
  ) {
    return "ffmpeg_failed";
  }
  return null;
}

function capitalizeSentence(text: string, lang: string | null | undefined): string {
  if (!isEnglish(lang) || !text) return text;
  return text.charAt(0).toUpperCase() + text.slice(1);
}

function retryButtonLabel(
  action: string | null | undefined,
  context: TaskFailureContext | undefined,
  translate: TaskMessageTranslate,
): string {
  if (context?.retryLabel && context.retryLabel.trim()) {
    return context.retryLabel.trim();
  }
  const key =
    action === "retry_burn"
      ? "tasks.retryBurn"
      : action === "retry_finalize"
        ? "tasks.retryFinalize"
        : "tasks.retry";
  return translate(key);
}

function retryActionText(
  action: string | null | undefined,
  context: TaskFailureContext | undefined,
  translate: TaskMessageTranslate,
): string {
  if (context?.retryLabel && context.retryLabel.trim()) {
    return translate("tasks.failure.actionRetryCustom", { label: context.retryLabel.trim() });
  }
  const key =
    action === "retry_burn"
      ? "tasks.failure.actionRetryBurn"
      : action === "retry_finalize"
        ? "tasks.failure.actionRetryFinalize"
        : "tasks.failure.actionRetryPost";
  return translate(key);
}

function precheckForRetry(
  effectiveLabel: FailureLabelId | null,
  translate: TaskMessageTranslate,
): string | null {
  if (
    effectiveLabel === "remux" ||
    effectiveLabel === "post" ||
    effectiveLabel === "burn" ||
    effectiveLabel === "probe" ||
    effectiveLabel === "sourceValidate"
  ) {
    return translate("tasks.failure.precheckPlayback");
  }
  if (effectiveLabel === "merge") {
    return translate("tasks.failure.precheckSegmentsAndDisk");
  }
  if (effectiveLabel === "customPost") {
    return translate("tasks.failure.precheckCustomCommand");
  }
  if (effectiveLabel === "finalize") {
    return translate("tasks.failure.precheckStorageFolder");
  }
  return null;
}

const DETAIL_AWARE_FIX_KEYS: Partial<
  Record<FailureCauseId, { details: string; drawer: string; plain: string }>
> = {
  ffmpeg_failed: {
    details: "tasks.failure.fixFfmpegFailed",
    drawer: "tasks.failure.fixFfmpegFailedDrawer",
    plain: "tasks.failure.fixFfmpegFailedMedia",
  },
  unrecognized_media: {
    details: "tasks.failure.fixUnrecognizedMedia",
    drawer: "tasks.failure.fixUnrecognizedMediaDrawer",
    plain: "tasks.failure.fixUnrecognizedMediaMedia",
  },
  no_output: {
    details: "tasks.failure.fixNoOutput",
    drawer: "tasks.failure.fixNoOutputDrawer",
    plain: "tasks.failure.fixNoOutputMedia",
  },
  manifest_corrupt: {
    details: "tasks.failure.fixManifestCorrupt",
    drawer: "tasks.failure.fixManifestCorruptDrawer",
    plain: "tasks.failure.fixManifestCorruptMedia",
  },
  retry_exhausted: {
    details: "tasks.failure.fixRetryExhausted",
    drawer: "tasks.failure.fixRetryExhaustedDrawer",
    plain: "tasks.failure.fixRetryExhaustedMedia",
  },
  source_validate_failed: {
    details: "tasks.failure.fixSourceValidateFailed",
    drawer: "tasks.failure.fixSourceValidateFailedDrawer",
    plain: "tasks.failure.fixSourceValidateFailedMedia",
  },
  output_validate_failed: {
    details: "tasks.failure.fixOutputValidateFailed",
    drawer: "tasks.failure.fixOutputValidateFailedDrawer",
    plain: "tasks.failure.fixOutputValidateFailedMedia",
  },
};

function hasVisibleDetailsButton(context: TaskFailureContext | undefined): boolean {
  const surface = context?.surface ?? "pending";
  if (surface === "history") return Boolean(context?.hasRun);
  if (surface === "pending") return Boolean(context?.hasRun) && context?.action !== "open_task";
  return false;
}

function nonRetryableFallbackHint(
  context: TaskFailureContext | undefined,
  translate: TaskMessageTranslate,
  lang?: string | null,
): string | null {
  const surface = context?.surface ?? "pending";
  const action = context?.action ?? null;
  if (surface === "drawer") {
    return capitalizeSentence(translate("tasks.failure.actionCheckBelow"), lang);
  }
  if (surface === "media") {
    return capitalizeSentence(translate("tasks.failure.actionCheckFile"), lang);
  }
  if (surface === "history") {
    return capitalizeSentence(
      translate(context?.hasRun ? "tasks.failure.actionNoRetryDetails" : "tasks.failure.actionCheckLibrary"),
      lang,
    );
  }
  if (action === "open_task" && context?.hasRun) {
    return capitalizeSentence(translate("tasks.failure.actionOpenTask"), lang);
  }
  if (action === "open_room") {
    return capitalizeSentence(translate("tasks.failure.actionOpenRoom"), lang);
  }
  if (action === "open_storage") {
    return capitalizeSentence(translate("tasks.failure.actionOpenStorage"), lang);
  }
  if (hasVisibleDetailsButton(context)) {
    return capitalizeSentence(translate("tasks.failure.actionNoRetryDetails"), lang);
  }
  if (context?.incidentCode === "task_failed" || context?.incidentCode === "record_failed") {
    return capitalizeSentence(translate("tasks.failure.actionCheckLibrary"), lang);
  }
  return null;
}

function adaptFixForContext(
  cause: FailureCauseId,
  effectiveLabel: FailureLabelId | null,
  context: TaskFailureContext | undefined,
  translate: TaskMessageTranslate,
): string {
  const surface = context?.surface ?? "pending";
  const retryAllowed = context?.retryAllowed === true;
  if (context?.taskKind === "danmaku" && cause === "write_permission") {
    return translate("tasks.failure.fixSubtitleWritePermission");
  }
  if (cause === "no_video") {
    return translate(
      effectiveLabel === "burn"
        ? "tasks.failure.fixNoVideoBurn"
        : "tasks.failure.fixNoVideo",
    );
  }
  if (cause === "timeout") {
    if (retryAllowed) {
      return translate(
        effectiveLabel === "customPost"
          ? "tasks.failure.fixTimeoutCustomRetry"
          : "tasks.failure.fixTimeoutRetry",
      );
    }
    return translate(
      effectiveLabel === "customPost"
        ? "tasks.failure.fixTimeoutCustomNoRetry"
        : "tasks.failure.fixTimeoutNoRetry",
    );
  }
  const variantKeys = DETAIL_AWARE_FIX_KEYS[cause];
  if (variantKeys) {
    const key =
      surface === "drawer"
        ? variantKeys.drawer
        : hasVisibleDetailsButton(context)
          ? variantKeys.details
          : variantKeys.plain;
    return translate(key);
  }
  return translate(FAILURE_CAUSE_KEYS[cause].fix);
}

function buildFailureActionHint(
  cause: FailureCauseId | null,
  effectiveLabel: FailureLabelId | null,
  context: TaskFailureContext | undefined,
  translate: TaskMessageTranslate,
  lang?: string | null,
): string | null {
  const retryAllowed = context?.retryAllowed === true;
  const action = context?.action ?? null;
  const surface = context?.surface ?? "pending";
  const hasRetryButton =
    retryAllowed &&
    (action === "retry_post" || action === "retry_burn" || action === "retry_finalize");

  if (surface === "event") return null;
  if (surface === "dialog") {
    if (!cause) {
      if (!hasRetryButton) return null;
      const precheck = precheckForRetry(effectiveLabel, translate);
      return precheck ? capitalizeSentence(precheck, lang) : null;
    }
    if (
      cause === "published_burn_unregistered" ||
      cause === "published_post_unregistered" ||
      cause === "published_merge_unregistered" ||
      cause === "published_unregistered"
    ) {
      return capitalizeSentence(
        hasRetryButton && cause !== "published_merge_unregistered" && cause !== "published_unregistered"
          ? translate("tasks.failure.fixPublishedRestartOrRetry")
          : adaptFixForContext(cause, effectiveLabel, context, translate),
        lang,
      );
    }
    return capitalizeSentence(adaptFixForContext(cause, effectiveLabel, { ...context, surface: "media" }, translate), lang);
  }

  if (!cause) {
    if (hasRetryButton) {
      const precheck = precheckForRetry(effectiveLabel, translate);
      const retryText = retryActionText(action, context, translate);
      return capitalizeSentence(
        precheck ? `${precheck}${translate("tasks.failure.thenJoin")}${retryText}` : retryText,
        lang,
      );
    }
    return nonRetryableFallbackHint(context, translate, lang);
  }

  const fix = adaptFixForContext(cause, effectiveLabel, context, translate);
  if (
    cause === "published_burn_unregistered" ||
    cause === "published_post_unregistered" ||
    cause === "published_merge_unregistered" ||
    cause === "published_unregistered"
  ) {
    if (hasRetryButton && cause !== "published_merge_unregistered" && cause !== "published_unregistered") {
      return capitalizeSentence(
        translate("tasks.failure.actionPublishedRetry", {
          label: retryButtonLabel(action, context, translate),
        }),
        lang,
      );
    }
    return capitalizeSentence(fix, lang);
  }
  if (NON_RETRYABLE_CAUSES.has(cause)) {
    if (surface === "pending" && action === "open_room" && cause === "empty_recording") {
      return capitalizeSentence(
        `${fix}${translate("tasks.failure.hintJoin")}${translate("tasks.failure.actionOpenRoom")}`,
        lang,
      );
    }
    if (surface === "pending" && action === "open_task" && context?.hasRun) {
      return capitalizeSentence(
        `${fix}${translate("tasks.failure.hintJoin")}${translate("tasks.failure.actionOpenTask")}`,
        lang,
      );
    }
    return capitalizeSentence(fix, lang);
  }

  if (hasRetryButton) {
    if (cause === "timeout") {
      return capitalizeSentence(
        `${fix}${translate("tasks.failure.hintJoin")}${retryActionText(action, context, translate)}`,
        lang,
      );
    }
    return capitalizeSentence(
      `${fix}${translate("tasks.failure.thenJoin")}${retryActionText(action, context, translate)}`,
      lang,
    );
  }

  if (surface === "pending" && action === "open_task" && context?.hasRun) {
    return capitalizeSentence(
      `${fix}${translate("tasks.failure.hintJoin")}${translate("tasks.failure.actionOpenTask")}`,
      lang,
    );
  }
  if (surface === "pending" && action === "open_room" && !fix.includes("直播间") && !/room/i.test(fix)) {
    return capitalizeSentence(
      `${fix}${translate("tasks.failure.hintJoin")}${translate("tasks.failure.actionOpenRoom")}`,
      lang,
    );
  }
  if (surface === "pending" && action === "open_storage" && !fix.includes("存储") && !/storage/i.test(fix)) {
    return capitalizeSentence(
      `${fix}${translate("tasks.failure.hintJoin")}${translate("tasks.failure.actionOpenStorage")}`,
      lang,
    );
  }
  return capitalizeSentence(fix, lang);
}

function joinSummaryAndHint(
  summary: string,
  hint: string | null,
  lang: string | null | undefined,
): string {
  if (!hint) return summary;
  const english = isEnglish(lang);
  const endsWithPunct = /[。！？.!?]$/.test(summary);
  const sep = endsWithPunct ? (english ? " " : "") : english ? ". " : "。";
  return `${summary}${sep}${hint}`;
}

/**
 * 面向普通用户的失败文案解析与推荐动作生成：
 * - 首屏只说具体影响、可信原因与真实可用下一步；
 * - 未知/噪声/中英混排/括号备注（如“受控失败”“可重试”“验收样本”）保留在脱敏后的 diagnostic 与检索中，不直接作为主标题；
 * - 绝不臆测未知原因、绝不虚构“已保留原片”或“会自动重试”；
 * - 按 surface 与真实按钮状态生成行动建议，不自指、不矛盾。
 */
export function formatTaskFailureDisplay(
  message: string | null | undefined,
  context: TaskFailureContext | undefined,
  translate: TaskMessageTranslate,
  lang?: string | null,
): TaskFailureDisplay {
  const safeRaw = typeof message === "string" ? sanitizeDisplayText(message).trim() : "";
  const fallbackLabel = labelFromTaskKind(context?.taskKind, context?.incidentCode, context?.postMode);

  if (!safeRaw) {
    const summary = fallbackLabel
      ? translate(FAILURE_IMPACT_KEYS[fallbackLabel])
      : translate("tasks.failure.noReason");
    const actionHint = buildFailureActionHint(null, fallbackLabel, context, translate, lang);
    return {
      kind: "failure",
      summary,
      actionHint,
      diagnostic: null,
      fullText: joinSummaryAndHint(summary, actionHint, lang),
    };
  }

  const cleaned = stripLegacyTechnicalPrefixes(safeRaw);
  if (cleaned === "应用上次退出时任务未完成" || cleaned === "The task was unfinished when the app last exited.") {
    const summary = translate("tasks.failure.unfinishedOnExit");
    const actionHint = buildFailureActionHint(null, fallbackLabel, context, translate, lang);
    return { kind: "failure", summary, actionHint, diagnostic: safeRaw, fullText: joinSummaryAndHint(summary, actionHint, lang) };
  }
  const parsed = parseOperationPrefix(cleaned);
  const effectiveLabel = parsed.label ?? fallbackLabel;
  const cause = detectFailureCause(cleaned, parsed.rest, effectiveLabel, parsed.modifier);
  const impactKey =
    effectiveLabel === "record" && cause && INTERRUPTED_RECORD_CAUSES.has(cause)
      ? "tasks.failure.impactRecordInterrupted"
      : effectiveLabel
        ? FAILURE_IMPACT_KEYS[effectiveLabel]
        : "tasks.failure.impactGeneric";
  const baseImpact = translate(impactKey);
  const impactText =
    parsed.modifier === "timeout"
      ? translate("tasks.failure.labelTimeout", { label: baseImpact })
      : parsed.modifier === "unexpectedExit"
        ? translate("tasks.failure.labelUnexpectedExit", { label: baseImpact })
        : baseImpact;

  let summary = impactText;
  if (cause) {
    const causeText =
      cause === "no_video" && effectiveLabel === "burn"
        ? translate("tasks.failure.causeNoVideoBurn")
        : translate(FAILURE_CAUSE_KEYS[cause].cause);
    if (STANDALONE_CAUSES.has(cause)) {
      summary = causeText;
    } else if (
      (parsed.modifier === "timeout" && cause === "timeout") ||
      (effectiveLabel && CAUSE_ALREADY_IN_LABEL.has(`${effectiveLabel}:${cause}`))
    ) {
      summary = impactText;
    } else if (effectiveLabel) {
      summary = translate("tasks.failure.pair", { label: impactText, reason: causeText });
    } else {
      summary = causeText;
    }
  }

  const actionHint = buildFailureActionHint(cause, effectiveLabel, context, translate, lang);
  return {
    kind: "failure",
    summary,
    actionHint,
    diagnostic: safeRaw,
    fullText: joinSummaryAndHint(summary, actionHint, lang),
  };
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
  if (trimmed === "SOOP 授权已变更，已在同场另起分片") {
    return plainMessage(translate("tasks.repair.soopIdentity"));
  }
  const size = /^SOOP 分片超出目标 (\d+) (\d+) (\d+) (\d+)$/.exec(trimmed);
  if (size) {
    const bytes = (value: string) => BigInt(value).toLocaleString(lang?.startsWith("zh") ? "zh-CN" : "en-US") + " B";
    return plainMessage(translate("tasks.repair.soopSize", {
      index: size[1], limit: bytes(size[2]), source: bytes(size[3]), output: bytes(size[4]),
    }));
  }
  const clockReview = "SOOP 分片时间待核实，已保留可用原片。位置：";
  if (trimmed.startsWith(clockReview)) {
    const locations = trimmed.slice(clockReview.length);
    return plainMessage(translate("tasks.repair.soopClock", { locations }));
  }
  if (trimmed.startsWith(REPAIR_PREFIX)) {
    const parsed = parseRepairMessage(trimmed);
    if (parsed) return formatRepair(parsed, translate, lang);
    return plainMessage(message);
  }
  const progress = formatProgress(trimmed, translate);
  if (progress) return progress;
  return plainMessage(message);
}

/**
 * 重试/后处理/烧录 Toast 的统一错误格式化：
 * - 对可明确识别的 ffmpeg_failed / ffmpeg_missing 复用 formatTaskFailureDisplay，避免原始错误直接弹出；
 * - 已保存未登记、登录已过期、不明错误及详细用户拒绝原因仍走 describeError，绝不吞掉原说明。
 */
export function formatTaskActionError(
  err: unknown,
  context: TaskFailureContext | undefined,
  translate: TaskMessageTranslate,
  lang?: string | null,
): string {
  if (err && typeof err === "object") {
    const record = err as { code?: unknown; message?: unknown };
    const code = typeof record.code === "string" ? record.code : null;
    const rawMsg = typeof record.message === "string" ? sanitizeDisplayText(record.message).trim() : "";
    if (code === "ffmpeg_missing") {
      return describeError(err, { t: translate, lng: isEnglish(lang) ? "en-US" : "zh-CN" });
    }
    if (code === "io" && context?.taskKind === "danmaku" && classifySystemIoError(rawMsg)) {
      return formatTaskFailureDisplay(rawMsg, context, translate, lang).fullText;
    }
    if (code === "ffmpeg_failed" && rawMsg && !parsePublishedUnregistered(rawMsg)) {
      const cleaned = stripLegacyTechnicalPrefixes(rawMsg);
      const parsed = parseOperationPrefix(cleaned);
      const effectiveLabel = parsed.label ?? labelFromTaskKind(context?.taskKind, context?.incidentCode, context?.postMode);
      const cause = detectFailureCause(cleaned, parsed.rest, effectiveLabel, parsed.modifier);
      if (cause && cause !== "ffmpeg_failed") {
        return formatTaskFailureDisplay(rawMsg, context, translate, lang).fullText;
      }
    }
  }
  return describeError(err, { t: translate, lng: isEnglish(lang) ? "en-US" : "zh-CN" });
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
