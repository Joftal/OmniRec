import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";
import type { RunClipSpec } from "../../lib/bindings/RunClipSpec";
import type { RunView } from "../../lib/bindings/RunView";
import type { TaskView } from "../../lib/bindings/TaskView";
import {
  qualityIdentityKey,
  stripQualityMediaSuffix,
  type MediaSpecInput,
} from "../recording/mediaSpecCore.ts";
import { reportIdForRun, safeLineName } from "../recording/recordingReport.ts";
import { stagesWithExports } from "./stageTimeline.ts";

export type MergeRunKind = "output" | "task";

// 成片以实际登记的来源为准。旧成片的任务历史可能已清理，仍有已完成的合并阶段。
export function mergeRunKind(run: Pick<RunView, "id" | "tasks" | "stages">): MergeRunKind | null {
  if (
    run.id.startsWith("session:") &&
    run.stages.some((stage) => stage.key === "merging" && stage.state === "done")
  ) return "output";
  return run.tasks.some((task) => task.kind === "merge") ? "task" : null;
}

// 合并完成时 Run 从独立任务变为成片，已打开的详情按同一个任务编号切到成片时间线。
export function mergedSelection(current: string | null, runs: RunView[]): string | null {
  if (!current?.startsWith("task:")) return current;
  const jobId = current.slice("task:".length);
  const output = runs.find((run) =>
    run.id.startsWith("session:") &&
    run.tasks.some((task) => task.id === jobId && task.kind === "merge" && task.state === "done"),
  );
  return output?.id ?? current;
}

function isStartedRecordingSession(run: RunView): boolean {
  if (!run.id.startsWith("session:") || run.state !== "recording" || run.stage === "starting") {
    return false;
  }
  const activeClip =
    Array.isArray(run.clips) && run.clips.some((clip) => clip.active === true);
  const runningRecord =
    Array.isArray(run.tasks) &&
    run.tasks.some(
      (task) => task.kind === "record" && task.state === "running" && !!task.sessionId,
    );
  return activeClip || runningRecord;
}

export type StartingHandoffMemory = {
  /** 当前跟踪的开录占位 id；为空表示没有正在进行的衔接。 */
  readonly startingId: string | null;
  /** 本次开录占位期间新出现且仍在录制中的同房 session id。 */
  readonly candidates: readonly string[];
};

export function createStartingHandoffMemory(): StartingHandoffMemory {
  return { startingId: null, candidates: [] };
}

export type SelectionTransition = {
  selectedId: string | null;
  memory: StartingHandoffMemory;
};

function isRecordingSessionObservation(run: RunView): boolean {
  return run.id.startsWith("session:") && run.state === "recording";
}

/**
 * 纯函数的选择衔接：返回新的选中项与衔接记忆，不修改任何入参。
 * - 合并任务→成片保持原有切换；
 * - 开录占位（starting:{roomId}）只跟随同房、本次占位期间新出现或已记住且仍在录制的唯一正式会话；
 * - 历史旧场、先前已存在的正式场次、失败/合并结束后不再录制的线索与多个候选都不猜测跳转；
 * - 仅把当前录制中的同房新会话纳入记忆，历史翻页新翻出的旧场不会误记。
 */
export function transitionSelection(
  current: string | null,
  runs: RunView[],
  previousRuns: readonly Pick<RunView, "id">[] = [],
  memory: StartingHandoffMemory = createStartingHandoffMemory(),
): SelectionTransition {
  const merged = mergedSelection(current, runs);
  if (merged !== current) {
    return { selectedId: merged, memory: createStartingHandoffMemory() };
  }
  if (!current?.startsWith("starting:")) {
    return { selectedId: current, memory: createStartingHandoffMemory() };
  }
  const roomId = current.slice("starting:".length);
  if (!roomId) {
    return { selectedId: current, memory: createStartingHandoffMemory() };
  }
  const currentStillPresent = runs.some((run) => run.id === current);
  const previousIds = new Set(previousRuns.map((run) => run.id));
  const sameRoomSessions = runs.filter(
    (run) => run.id.startsWith("session:") && run.room?.id === roomId,
  );
  const recordingSessions = sameRoomSessions.filter(isRecordingSessionObservation);
  const recordingIds = new Set(recordingSessions.map((run) => run.id));
  const candidates: string[] = [];
  if (memory.startingId === current) {
    for (const id of memory.candidates) {
      if (recordingIds.has(id) && !candidates.includes(id)) candidates.push(id);
    }
  }
  for (const run of recordingSessions) {
    if (!previousIds.has(run.id) && !candidates.includes(run.id)) {
      candidates.push(run.id);
    }
  }
  const candidateSet = new Set(candidates);
  const startedCandidates = sameRoomSessions.filter(
    (run) =>
      isStartedRecordingSession(run) &&
      (!previousIds.has(run.id) || candidateSet.has(run.id)),
  );
  if (startedCandidates.length === 1) {
    // 占位与正式会话重叠时立即切入正式详情；切换完成后不再保留本次占位记忆。
    return {
      selectedId: startedCandidates[0].id,
      memory: createStartingHandoffMemory(),
    };
  }
  if (!currentStillPresent) {
    // 占位已消失且没有唯一安全候选：本次尝试结束或无法判定，丢弃关联记忆。
    return { selectedId: current, memory: createStartingHandoffMemory() };
  }
  return {
    selectedId: current,
    memory: { startingId: current, candidates },
  };
}

/** 兼容旧调用：以空记忆执行一次纯选择衔接，只返回选中项。 */
export function startingSelection(
  current: string | null,
  runs: RunView[],
  previousRuns: readonly Pick<RunView, "id">[] = [],
): string | null {
  return transitionSelection(current, runs, previousRuns).selectedId;
}

/** 任务详情选择衔接：先处理合并任务→成片，再处理开录中占位→正式录制。 */
export function handoffSelection(
  current: string | null,
  runs: RunView[],
  previousRuns: readonly Pick<RunView, "id">[] = [],
): string | null {
  return transitionSelection(current, runs, previousRuns).selectedId;
}

type RunSpecSource = Pick<
  RunView,
  | "id"
  | "mediaKind"
  | "quality"
  | "videoWidth"
  | "videoHeight"
  | "specsMixed"
  | "outputMixedDimensions"
  | "clips"
  | "tasks"
  | "stages"
>;

type RecordingSpecOverlay = Pick<
  RecordingInfo,
  "sessionId" | "quality" | "videoWidth" | "videoHeight"
>;

type ClipSpecSource = Pick<
  RunClipSpec,
  "sessionId" | "clipIndex" | "quality" | "videoWidth" | "videoHeight" | "status" | "active"
>;

function trimmedOrNull(value: string | null | undefined): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed || null;
}

function validDimPair(
  width: number | null | undefined,
  height: number | null | undefined,
): [number, number] | null {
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
  return [width, height];
}

function comparableQualityKey(value: string | null | undefined): string | null {
  return qualityIdentityKey(value);
}

/**
 * 把任务中心的 RunView（含可选的实时录制快照）映射为统一的 `mediaSpecLabel` 输入：
 * - 合并成片始终走 `mediaKind: "merge"`，映射 `outputMixedDimensions`，绝不冒充录制档位；
 * - 多段规格不一致时仅传 `specsMixed: true`，绝不用当前活动段代表整组；
 * - 后端 `specsMixed: false` 且实时录制值与同 session 的 activeClip 一致时，不因其它片段
 *   的展示名差异（同档改名）重新判成混合；已确认的实测尺寸差异仍保留，旧字段缺失时保守重算；
 * - 独立非录制任务（如排队中的合并任务）且无媒体规格时返回 null。
 */
export function resolveRunMediaSpec(
  run: RunSpecSource,
  recording?: RecordingSpecOverlay | null,
): MediaSpecInput | null {
  const isMergeOutput = run.mediaKind === "merge" || mergeRunKind(run) === "output";
  if (isMergeOutput) {
    const dims = validDimPair(run.videoWidth, run.videoHeight);
    return {
      quality: null,
      videoWidth: dims ? dims[0] : null,
      videoHeight: dims ? dims[1] : null,
      mediaKind: "merge",
      outputMixedDimensions: run.outputMixedDimensions ?? null,
      specsMixed: false,
    };
  }
  if (run.specsMixed === true) {
    return {
      quality: null,
      videoWidth: null,
      videoHeight: null,
      mediaKind: "recording",
      outputMixedDimensions: null,
      specsMixed: true,
    };
  }
  const clips = Array.isArray(run.clips) ? run.clips : [];
  if (recording) {
    const recQuality = trimmedOrNull(recording.quality);
    const recDims = validDimPair(recording.videoWidth, recording.videoHeight);
    if (clips.length <= 1) {
      const onlyClip = clips[0] ?? null;
      const matchesSingle = !onlyClip || onlyClip.sessionId === recording.sessionId;
      if (matchesSingle) {
        const dims =
          recDims ??
          (onlyClip
            ? validDimPair(onlyClip.videoWidth, onlyClip.videoHeight)
            : validDimPair(run.videoWidth, run.videoHeight));
        return {
          quality:
            recQuality ?? (onlyClip ? trimmedOrNull(onlyClip.quality) : trimmedOrNull(run.quality)),
          videoWidth: dims ? dims[0] : null,
          videoHeight: dims ? dims[1] : null,
          mediaKind: "recording",
          outputMixedDimensions: null,
          specsMixed: false,
        };
      }
    } else {
      const activeClip = clips.find((clip) => clip.sessionId === recording.sessionId) ?? null;
      if (activeClip) {
        const activeClipQuality = trimmedOrNull(activeClip.quality);
        const activeQuality = recQuality ?? activeClipQuality;
        const activeClipDims = validDimPair(activeClip.videoWidth, activeClip.videoHeight);
        const activeDims = recDims ?? activeClipDims;
        const activeQualityKey = comparableQualityKey(activeQuality);
        const liveMatchesActiveClip =
          (recQuality === null ||
            (activeClipQuality !== null &&
              comparableQualityKey(recQuality) === comparableQualityKey(activeClipQuality))) &&
          (recDims === null ||
            (activeClipDims !== null &&
              recDims[0] === activeClipDims[0] &&
              recDims[1] === activeClipDims[1]));
        // 后端已按真实 qn 判定 specsMixed；仅当显式为 false 且录制实时值与 activeClip
        // 一致时，信任后端忽略其它片段的展示名差异（同档可完全改名）。
        // 实测尺寸差异仍保留；旧数据缺少该字段时保持保守重算。
        const trustBackendSpecsMixed =
          run.specsMixed === false && liveMatchesActiveClip;
        const liveDiffers = clips.some((clip) => {
          if (clip.sessionId === recording.sessionId) return false;
          const clipQualityKey = comparableQualityKey(clip.quality);
          const clipDims = validDimPair(clip.videoWidth, clip.videoHeight);
          const dimensionsDiffer =
            (clipDims ? clipDims[0] : null) !== (activeDims ? activeDims[0] : null) ||
            (clipDims ? clipDims[1] : null) !== (activeDims ? activeDims[1] : null);
          if (dimensionsDiffer) return true;
          return !trustBackendSpecsMixed && clipQualityKey !== activeQualityKey;
        });
        if (liveDiffers) {
          return {
            quality: null,
            videoWidth: null,
            videoHeight: null,
            mediaKind: "recording",
            outputMixedDimensions: null,
            specsMixed: true,
          };
        }
        return {
          quality: activeQuality,
          videoWidth: activeDims ? activeDims[0] : null,
          videoHeight: activeDims ? activeDims[1] : null,
          mediaKind: "recording",
          outputMixedDimensions: null,
          specsMixed: false,
        };
      }
    }
  }
  const runDims = validDimPair(run.videoWidth, run.videoHeight);
  const runQuality = trimmedOrNull(run.quality);
  if (run.mediaKind === "recording" || runQuality !== null || runDims !== null) {
    return {
      quality: runQuality,
      videoWidth: runDims ? runDims[0] : null,
      videoHeight: runDims ? runDims[1] : null,
      mediaKind: "recording",
      outputMixedDimensions: null,
      specsMixed: false,
    };
  }
  return null;
}

/** 单段规格始终按 `recording` 展示且绝不传 `specsMixed: true`；仅在同一 sessionId 时叠加实时确认值。 */
export function resolveClipMediaSpec(
  clip: Pick<RunClipSpec, "sessionId" | "quality" | "videoWidth" | "videoHeight">,
  recording?: RecordingSpecOverlay | null,
): MediaSpecInput {
  const matched = recording && recording.sessionId === clip.sessionId ? recording : null;
  const dims =
    (matched ? validDimPair(matched.videoWidth, matched.videoHeight) : null) ??
    validDimPair(clip.videoWidth, clip.videoHeight);
  return {
    quality: (matched ? trimmedOrNull(matched.quality) : null) ?? trimmedOrNull(clip.quality),
    videoWidth: dims ? dims[0] : null,
    videoHeight: dims ? dims[1] : null,
    mediaKind: "recording",
    outputMixedDimensions: null,
    specsMixed: false,
  };
}

/**
 * 将 `recording://report-changed` 的组/会话 ID 映射到当前任务中心正在展示的报告 ID。
 * 只返回真正包含该会话或任务的 Run 报告 ID，避免整页刷新。
 */
export function expandTaskReportChangedIds(
  changedId: string,
  runs: ReadonlyArray<Pick<RunView, "id" | "clips" | "tasks">>,
  recordingByRunId?: Readonly<
    Record<string, Pick<RecordingInfo, "sessionId" | "taskId"> | null | undefined>
  >,
): string[] {
  const normalized = changedId.trim();
  const out: string[] = normalized ? [normalized] : [];
  if (!normalized) return out;
  for (const run of runs) {
    const recording = recordingByRunId?.[run.id] ?? null;
    const reportId = reportIdForRun(run, recording);
    if (!reportId) continue;
    const matched =
      normalized === reportId ||
      run.id === `session:${normalized}` ||
      (Array.isArray(run.clips) && run.clips.some((clip) => clip.sessionId === normalized)) ||
      run.tasks.some((task) => task.sessionId === normalized) ||
      Boolean(
        recording &&
          (trimmedOrNull(recording.sessionId) === normalized ||
            trimmedOrNull(recording.taskId) === normalized),
      );
    if (matched && !out.includes(reportId)) {
      out.push(reportId);
    }
  }
  return out;
}

export type RunDiagnosticsOptions = {
  formatTime: (seconds: number | null | undefined) => string;
  formatDuration: (ms: number) => string;
  formatSpec: (spec: MediaSpecInput) => string;
  localizeQuality?: (value: string) => string;
  localizeLine?: (value: string) => string;
  missingLineLabel?: string;
  localizeCodec?: (value: string | null | undefined) => string;
  localizeFormat?: (value: string | null | undefined) => string;
  recording?: Pick<
    RecordingInfo,
    | "sessionId"
    | "quality"
    | "videoWidth"
    | "videoHeight"
    | "targetQuality"
    | "line"
    | "codec"
    | "sourceFormat"
  > | null;
  reportLines?: readonly string[] | null;
};

const POST_MODE_KEYS: Record<string, string> = {
  source: "tasks.postModeSource",
  convert: "tasks.postModeConvert",
  custom: "tasks.postModeCustom",
};

export const TASK_KIND_KEYS: Record<string, string> = {
  record: "tasks.kindRecord",
  post: "tasks.kindPost",
  remux: "tasks.kindRemux",
  merge: "tasks.kindMerge",
  danmaku: "tasks.kindDanmaku",
  burn: "tasks.kindBurn",
  finalize: "tasks.kindFinalize",
};

/** 任务类型展示的统一入口：仅当 post 任务带有精确 custom 证据时使用自定义后处理语义。 */
export function taskKindKey(
  task: Pick<TaskView, "kind" | "detail"> | null | undefined,
): string {
  if (task?.kind === "post" && task?.detail === "custom") return "tasks.postModeCustom";
  return TASK_KIND_KEYS[task?.kind ?? ""] ?? "tasks.kindPost";
}

export function taskKindLabel(
  t: (key: string) => string,
  task: Pick<TaskView, "kind" | "detail"> | null | undefined,
): string {
  return t(taskKindKey(task));
}

const MEDIA_TOKEN_LABELS: Record<string, string> = {
  flv: "FLV",
  "http-flv": "HTTP-FLV",
  hls: "HLS",
  ts: "TS",
  fmp4: "fMP4",
  mp4: "MP4",
  mkv: "MKV",
  m3u8: "M3U8",
  "hls/ts": "HLS/TS",
  "hls/fmp4": "HLS/fMP4",
  "mpeg-ts": "MPEG-TS",
  mpegts: "MPEG-TS",
  h264: "H.264",
  "h.264": "H.264",
  avc: "AVC",
  h265: "H.265",
  "h.265": "H.265",
  hevc: "HEVC",
  av1: "AV1",
  vp9: "VP9",
  aac: "AAC",
};

const UNKNOWN_CODEC_TOKENS = new Set(["未知编码", "unknown codec"]);

const QUALITY_WORD_PATTERN = [
  "杜比全景声",
  "原画真彩",
  "源码率",
  "最高可用",
  "高码率",
  "高帧率",
  "高帧数",
  "原画",
  "蓝光",
  "超清",
  "高清",
  "流畅",
  "极速",
  "标清",
  "杜比",
  "画质待确认",
  "画质(?:\\s+[A-Za-z0-9_-]+)?",
  "未知(?:画质|档)?",
  "High frame count",
  "High frame rate",
  "High bitrate",
  "Dolby Atmos",
  "Original(?:\\s*·\\s*True color)?",
  "Source bitrate",
  "Best available",
  "Blu-ray",
  "Ultra HD",
  "HD",
  "Smooth",
  "Fastest",
  "SD",
  "Dolby",
].join("|");

const QUALITY_TAG_PATTERN = [
  "High frame count",
  "High frame rate",
  "High bitrate",
  "高帧率",
  "高帧数",
  "高码率",
  "HEVC",
  "H\\.264",
  "H\\.265",
  "H264",
  "H265",
  "AV1",
  "AVC",
  "HDR",
  "SDR",
  "\\d+\\s*(?:帧|fps)",
].join("|");

const QUALITY_TAG_GROUP = `[（(]\\s*(?:${QUALITY_TAG_PATTERN})(?:\\s*(?:·|,|，|/)\\s*(?:${QUALITY_TAG_PATTERN}))*\\s*[）)]`;
const QUALITY_RESOLUTION_PATTERN = "(?:[248]K(?:\\d+)?|\\d{3,4}[pP](?:\\d+)?)";
const QUALITY_SUFFIX_ITEM = `(?:\\d+K(?:\\d+)?|\\d+[pP](?:\\d+)?|\\d+(?:\\.\\d+)?[KM]?|\\d+\\s*(?:fps|帧)|HDR|SDR|(?:${QUALITY_TAG_PATTERN})|${QUALITY_TAG_GROUP})`;

// 完整档名可带分辨率前缀与括号附加标签，例如
// “2K 原画（高帧率）”“1080P 高码率（高帧率）”“蓝光30M（高帧率 · HEVC）”。
const QUALITY_TOKEN_RE = new RegExp(
  `^(?:(?:${QUALITY_RESOLUTION_PATTERN})\\s*)?(?:${QUALITY_WORD_PATTERN})(?:\\s*(?:${QUALITY_SUFFIX_ITEM}))*$` +
    `|^(?:${QUALITY_RESOLUTION_PATTERN})(?:\\s*(?:${QUALITY_SUFFIX_ITEM}))*$` +
    `|^${QUALITY_TAG_GROUP}(?:\\s*${QUALITY_TAG_GROUP})*$`,
  "i",
);

/** 只在括号外按分隔点切分，保留“（高帧率 · HEVC）”这类完整附加标签。 */
function splitDetailParts(text: string): string[] {
  const parts: string[] = [];
  let depth = 0;
  let start = 0;
  for (let index = 0; index < text.length; index += 1) {
    const char = text[index];
    if (char === "（" || char === "(") depth += 1;
    else if (char === "）" || char === ")") depth = Math.max(0, depth - 1);
    else if (char === "·" && depth === 0) {
      parts.push(text.slice(start, index));
      start = index + 1;
    }
  }
  parts.push(text.slice(start));
  return parts.map((part) => part.trim()).filter(Boolean);
}

export type TaskDetailContext = {
  kind?: string | null;
  stage?: string | null;
  state?: string | null;
  detail?: string | null;
};

export type TaskDetailFormatOptions = {
  lang?: string | null;
  localizeQuality?: (value: string) => string;
};

function isEnglishLang(lang: string | null | undefined): boolean {
  return (lang ?? "").trim().toLowerCase().startsWith("en");
}

function isMediaToken(token: string): boolean {
  const lower = token.trim().toLowerCase();
  return lower in MEDIA_TOKEN_LABELS || UNKNOWN_CODEC_TOKENS.has(lower);
}

function normalizeMediaToken(
  token: string,
  translate: (key: string) => string,
): string {
  const lower = token.trim().toLowerCase();
  if (UNKNOWN_CODEC_TOKENS.has(lower)) return translate("tasks.unknownCodec");
  return MEDIA_TOKEN_LABELS[lower] ?? token.trim();
}

function localizeQualityPart(
  part: string,
  localizeQuality: (value: string) => string,
  english: boolean,
): string {
  const localized = localizeQuality(part).trim() || part;
  return english ? localized.replace(/(\d+)\s*帧/g, "$1fps") : localized;
}

/**
 * 仅对约定结构的 `stage.detail` / `task.detail` 做展示层本地化（绝不处理故障等自由文本 `message`）：
 * - `post` / `remux` 的精确模式枚举：`source` / `convert` / `custom`；
 * - `record` 的纯画质标签或「画质 · 格式 · 编码」描述符（保留格式/编码，纯画质与实际规格共用 `localizeQuality`）；
 * - 未识别、未知或含非规格说明的文本原样返回，避免覆盖故障或其他消息。
 */
export function formatTaskDetailText(
  context: TaskDetailContext | null | undefined,
  translate: (key: string) => string,
  options: TaskDetailFormatOptions = {},
): string | null {
  const raw = context?.detail;
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;

  const kind = (context?.kind ?? "").trim().toLowerCase();
  const stage = (context?.stage ?? "").trim().toLowerCase();
  const lower = trimmed.toLowerCase();

  if (kind === "post" || kind === "remux" || stage === "post") {
    const key = POST_MODE_KEYS[lower];
    return key ? translate(key) : raw;
  }

  if (kind === "record" || stage === "record" || stage === "recording") {
    const parts = splitDetailParts(trimmed);
    if (parts.length === 0) return raw;
    const mediaStart = parts.length;
    let suffixIndex = mediaStart;
    while (suffixIndex > 0 && isMediaToken(parts[suffixIndex - 1])) {
      suffixIndex -= 1;
    }
    const qualityParts = parts.slice(0, suffixIndex);
    const mediaParts = parts.slice(suffixIndex);
    if (
      qualityParts.length > 0 &&
      !qualityParts.every((part) => QUALITY_TOKEN_RE.test(part))
    ) {
      return raw;
    }
    if (qualityParts.length === 0 && mediaParts.length === 0) {
      return raw;
    }
    const localizeQuality = options.localizeQuality ?? ((value: string) => value);
    const english = isEnglishLang(options.lang);
    const out: string[] = [];
    for (const part of qualityParts) {
      out.push(localizeQualityPart(part, localizeQuality, english));
    }
    for (const part of mediaParts) {
      out.push(normalizeMediaToken(part, translate));
    }
    return out.join(" · ");
  }

  return raw;
}

export type ClipDisplayStateKey =
  | "recording"
  | "finalizing"
  | "done"
  | "failed"
  | "cancelled"
  | "interrupted"
  | "partial"
  | "queued"
  | "running"
  | "pending"
  | "skipped";

export type ClipDisplayState = {
  state: ClipDisplayStateKey | null;
  /** 仅当该片段此刻确实在采集时为 true。 */
  active: boolean;
};

const DIRECT_CLIP_STATUS_MAP: Record<string, ClipDisplayStateKey> = {
  finished: "done",
  done: "done",
  failed: "failed",
  cancelled: "cancelled",
  canceled: "cancelled",
  aborted: "interrupted",
  interrupted: "interrupted",
  partial: "partial",
  finalizing: "finalizing",
  queued: "queued",
  running: "running",
  active: "running",
  pending: "pending",
  skipped: "skipped",
};

/**
 * 统一判定任务详情里单个 Clip 行的展示状态，保证录制/收尾/已完成一致：
 * - 仅在 `run.state === "recording"` 且匹配当前活跃采集片段时显示“录制中”；
 * - 刚停录进入收尾或切段后的旧段即使数据库仍为 `status: "recording"`，也显示“收尾中”；
 * - `finished` / `aborted` 等数据库终态正确映射到完成/已中断；
 * - 历史或未知/不一致状态返回 `state: null`，中性展示不臆测。
 */
export function resolveClipDisplayState(
  run: Pick<RunView, "state" | "stage" | "tasks">,
  clip: Pick<RunClipSpec, "sessionId" | "status" | "active">,
  recording?: Pick<RecordingInfo, "sessionId"> | null,
): ClipDisplayState {
  const runState = (run.state ?? "").trim().toLowerCase();
  const runStage = (run.stage ?? "").trim().toLowerCase();
  const rawStatus = (clip.status ?? "").trim().toLowerCase();
  const matchesRecording = recording != null && recording.sessionId === clip.sessionId;
  const hasOtherRecording = recording != null && recording.sessionId !== clip.sessionId;

  if (
    runState === "recording" &&
    (matchesRecording || (clip.active === true && !hasOtherRecording))
  ) {
    return { state: "recording", active: true };
  }

  const mapped = DIRECT_CLIP_STATUS_MAP[rawStatus];
  if (mapped) {
    return { state: mapped, active: false };
  }

  if (rawStatus === "recording" || clip.active === true) {
    const clipFinalize = run.tasks.find(
      (task) => task.kind === "finalize" && task.sessionId === clip.sessionId,
    );
    const finalizeState = (clipFinalize?.state ?? "").trim().toLowerCase();
    if (finalizeState === "failed") return { state: "failed", active: false };
    if (finalizeState === "interrupted") return { state: "interrupted", active: false };
    if (finalizeState === "cancelled" || finalizeState === "canceled") {
      return { state: "cancelled", active: false };
    }
    if (finalizeState === "running" || finalizeState === "queued") {
      return { state: "finalizing", active: false };
    }
    if (
      runState === "finalizing" ||
      runStage === "finalizing" ||
      runState === "recording" ||
      runState === "running" ||
      runState === "queued"
    ) {
      return { state: "finalizing", active: false };
    }
    if (runState === "interrupted") return { state: "interrupted", active: false };
    if (runState === "cancelled" || runState === "canceled") {
      return { state: "cancelled", active: false };
    }
    return { state: null, active: false };
  }

  return { state: null, active: false };
}

type RunTimeSource = Pick<
  RunView,
  "id" | "mediaKind" | "state" | "tasks" | "stages" | "endedAt" | "captureEndedAt"
>;

/** 原录制的 endedAt 包含后续活动，仅用于排序。旧快照缺少停录时间时保留未知。 */
export function displayRunEnd(run: RunTimeSource): number | null {
  const recording =
    run.mediaKind === "recording" ||
    (run.mediaKind == null && run.id.startsWith("session:") && mergeRunKind(run) !== "output");
  if (!recording) return run.endedAt;
  if (run.state === "recording") return null;
  const end = run.captureEndedAt;
  return end != null && Number.isFinite(end) && end > 0 ? end : null;
}

/** 生成任务详情复制诊断文本，完整保留规格、每段规格、目标/线路/编码与录制报告。 */
export function formatRunDiagnostics(
  run: RunSpecSource & RunTimeSource &
    Pick<RunView, "stage" | "room" | "startedAt" | "durationMs" | "bytes">,
  options: RunDiagnosticsOptions,
): string {
  const localizeQuality = options.localizeQuality ?? ((value: string) => value);
  const recording = options.recording ?? null;
  const spec = resolveRunMediaSpec(run, recording);
  const isMerge = run.mediaKind === "merge" || mergeRunKind(run) === "output";
  const pureQuality =
    !isMerge && spec && spec.specsMixed !== true
      ? stripQualityMediaSuffix(spec.quality)
      : null;
  const qualityValue = pureQuality
    ? localizeQuality(pureQuality) || pureQuality
    : "-";
  const lines = [
    `run: ${run.id}`,
    `state: ${run.state}${run.stage !== run.state ? " / " + run.stage : ""}`,
    `mediaKind: ${isMerge ? "merge" : (run.mediaKind ?? "-")}`,
    `platform: ${run.room?.platform ?? "-"}`,
    `room: ${run.room?.id ?? "-"} (${run.room?.roomKey ?? "-"})`,
    `host: ${run.room?.hostName ?? "-"}`,
    `started: ${options.formatTime(run.startedAt)}`,
    `ended: ${options.formatTime(displayRunEnd(run))}`,
    `duration: ${options.formatDuration(run.durationMs)}`,
    `bytes: ${run.bytes}`,
    `quality: ${qualityValue}`,
    `spec: ${spec ? options.formatSpec(spec) : "-"}`,
  ];
  if (spec?.specsMixed === true) {
    lines.push("specsMixed: true");
  }
  if (isMerge && typeof run.outputMixedDimensions === "boolean") {
    lines.push(`outputMixedDimensions: ${run.outputMixedDimensions}`);
  }
  if (recording) {
    const targetQuality = stripQualityMediaSuffix(trimmedOrNull(recording.targetQuality));
    if (targetQuality) {
      lines.push(`targetQuality: ${localizeQuality(targetQuality) || targetQuality}`);
    }
    const safeLine = safeLineName(recording.line);
    lines.push(
      `line: ${safeLine ? (options.localizeLine ? options.localizeLine(safeLine) : safeLine) : (options.missingLineLabel ?? "-")}`,
    );
    const codec = options.localizeCodec?.(recording.codec) || trimmedOrNull(recording.codec);
    if (codec) lines.push(`codec: ${codec}`);
    const sourceFormat =
      options.localizeFormat?.(recording.sourceFormat) || trimmedOrNull(recording.sourceFormat);
    if (sourceFormat) lines.push(`sourceFormat: ${sourceFormat}`);
  }
  const clips: ReadonlyArray<ClipSpecSource> = Array.isArray(run.clips) ? run.clips : [];
  if (clips.length > 0) {
    const clipParts = clips.map((clip) => {
      const clipSpec = options.formatSpec(resolveClipMediaSpec(clip, recording));
      const clipState = resolveClipDisplayState(run, clip, recording);
      const flags = [clip.sessionId, clip.status];
      if (clipState.active) {
        flags.push("active");
      } else if (
        clipState.state === "finalizing" &&
        clip.status.trim().toLowerCase() === "recording"
      ) {
        flags.push("finalizing");
      }
      return `#${clip.clipIndex}=${clipSpec} (${flags.join(", ")})`;
    });
    lines.push(`clips: ${clipParts.join("; ")}`);
  }
  const reportText = (options.reportLines ?? [])
    .map((line) => line.trim())
    .filter(Boolean);
  if (reportText.length > 0) {
    lines.push(`report: ${reportText.join(" | ")}`);
  }
  lines.push(`stages: ${stagesWithExports(run).map((stage) => stage.key + "=" + stage.state).join(", ")}`);
  lines.push(
    `tasks: ${run.tasks.map((task) => task.id + "=" + task.state + (task.stage ? "/" + task.stage : "")).join(", ")}`,
  );
  return lines.join("\n");
}
