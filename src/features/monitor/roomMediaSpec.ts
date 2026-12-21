import type { MediaSpecInput } from "../recording/mediaSpecCore.ts";
import { safeLineName } from "../recording/recordingReport.ts";
import { recordingTaskId } from "./liveDuration.ts";
import { lineChoiceValue } from "./streamChoiceText.ts";

/** 正在录制时，开播与开始录制可能相隔很久。暂停监控后不将旧房态当作当前场次。 */
export function roomTimeLabel(
  room: { isLive: boolean; monitorPaused: boolean; startedAt: number | null },
  recording: { startedAt: number } | null,
  last: { startedAt: number } | undefined,
) {
  const liveStart = room.isLive && !room.monitorPaused ? room.startedAt : null;
  if (!recording && last) {
    return { key: "monitor.timeLastStart", seconds: last.startedAt } as const;
  }
  if (liveStart && liveStart > 0) {
    return { key: "monitor.timeLiveStart", seconds: liveStart } as const;
  }
  if (recording?.startedAt && recording.startedAt > 0) {
    return { key: "monitor.timeRecordingStart", seconds: recording.startedAt } as const;
  }
  return null;
}

type RoomSpecFields = {
  lastSessionId: string | null;
  lastSessionStartedAt: number | null;
  lastSessionQuality: string | null;
  lastSessionVideoWidth?: number | null;
  lastSessionVideoHeight?: number | null;
  lastSessionSpecsMixed?: boolean | null;
};

type RecordingSpecFields = {
  sessionId: string;
  taskId?: string | null;
  quality: string;
  videoWidth?: number | null;
  videoHeight?: number | null;
};

export type RoomMediaSpecInput = {
  room: RoomSpecFields;
  recording: RecordingSpecFields | null;
  recordingTransition?: string;
};

export type RoomMediaSpecSource = "recording" | "last" | "none";

export type ResolvedRoomMediaSpec = {
  source: RoomMediaSpecSource;
  spec: MediaSpecInput | null;
};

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

function trimmedOrNull(value: string | null | undefined): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed || null;
}

/**
 * 监控页规格来源判定：
 * - 正在录制时只看当前正式录制快照，绝不回退或混合 `room.lastSession*`；
 * - 停录后若存在最近一场录制记录，使用后端汇总（含 `lastSessionSpecsMixed`）；
 * - 从未录制时返回 `source: "none"`，不冒称已录。
 */
export function resolveRoomMediaSpec(view: RoomMediaSpecInput): ResolvedRoomMediaSpec {
  if (view.recording) {
    const dims = validDimPair(view.recording.videoWidth, view.recording.videoHeight);
    return {
      source: "recording",
      spec: {
        quality: trimmedOrNull(view.recording.quality),
        videoWidth: dims ? dims[0] : null,
        videoHeight: dims ? dims[1] : null,
        mediaKind: "recording",
        outputMixedDimensions: null,
        specsMixed: false,
      },
    };
  }
  // 已进入开录流程，上一场的实测值不能用于当前任务。
  if (view.recordingTransition === "starting") {
    return { source: "recording", spec: { mediaKind: "recording" } };
  }
  const room = view.room;
  const dims = validDimPair(room.lastSessionVideoWidth, room.lastSessionVideoHeight);
  const quality = trimmedOrNull(room.lastSessionQuality);
  const specsMixed = room.lastSessionSpecsMixed === true;
  const hasLastSession =
    trimmedOrNull(room.lastSessionId) !== null ||
    room.lastSessionStartedAt !== null ||
    quality !== null ||
    dims !== null ||
    specsMixed;
  if (!hasLastSession) {
    return { source: "none", spec: null };
  }
  return {
    source: "last",
    spec: {
      quality,
      videoWidth: specsMixed ? null : (dims ? dims[0] : null),
      videoHeight: specsMixed ? null : (dims ? dims[1] : null),
      mediaKind: "recording",
      outputMixedDimensions: null,
      specsMixed,
    },
  };
}

/**
 * 监控列表与详情共用的报告 ID：
 * - 录制中只取当前正式录制任务/会话 ID，绝不退回上一场 `lastSessionId`；
 * - 停录后取最近一场 `lastSessionId`。
 */
export function monitorReportIdForView(view: RoomMediaSpecInput): string | null {
  if (view.recording) {
    return recordingTaskId(view.recording) || null;
  }
  return view.recordingTransition === "starting" ? null : trimmedOrNull(view.room.lastSessionId);
}

/**
 * 报告变化事件可能携带组 ID 或当前会话 ID；只展开到真正受影响的房间报告 ID。
 * 正在录制的房间绝不因上一场 `lastSessionId` 的旧事件触发当前报告刷新。
 */
export function expandMonitorReportChangedIds(
  changedId: string,
  views: ReadonlyArray<RoomMediaSpecInput>,
): string[] {
  const normalized = changedId.trim();
  const out: string[] = normalized ? [normalized] : [];
  if (!normalized) return out;
  for (const view of views) {
    const reportId = monitorReportIdForView(view);
    if (!reportId) continue;
    const matched = view.recording
      ? normalized === reportId ||
        normalized === trimmedOrNull(view.recording.sessionId) ||
        normalized === trimmedOrNull(view.recording.taskId)
      : normalized === reportId;
    if (matched && !out.includes(reportId)) {
      out.push(reportId);
    }
  }
  return out;
}

export type LineLabelItem = {
  name: string;
  lineId?: string | null;
};

export type LineLabelTranslator = (
  key: string,
  params?: Record<string, string>,
) => string;

function safeMonitorLineName(value: unknown): string | null {
  const safe = safeLineName(value);
  if (!safe) return null;
  // 斗鱼无 CDN 名时的内部占位 line1/line2 不作为展示名。
  if (/^line\s*\d+$/i.test(safe.trim())) return null;
  return safe;
}

/**
 * 线路菜单显示名：内部选择值仍由 `lineChoiceValue`（lineId 优先，回落 name）决定，
 * 展示层对名称脱敏；不可展示的名称使用带序号的「线路 N」，同名可读线路也编号区分。
 */
export function formatLineOptionLabels(
  items: ReadonlyArray<LineLabelItem>,
  translate: LineLabelTranslator,
  localizeLine: (value: string) => string,
): Map<string, string> {
  const seen = new Set<string>();
  const entries: Array<{ value: string; base: string }> = [];
  items.forEach((line, index) => {
    const value = lineChoiceValue(line);
    if (!value || seen.has(value)) return;
    seen.add(value);
    const safe = safeMonitorLineName(line.name);
    const localized = safe ? localizeLine(safe).trim() || safe : "";
    entries.push({
      value,
      base: localized || translate("watch.playback.lineNumber", { number: String(index + 1) }),
    });
  });
  const counts = new Map<string, number>();
  for (const entry of entries) {
    counts.set(entry.base, (counts.get(entry.base) ?? 0) + 1);
  }
  const seenBase = new Map<string, number>();
  const labels = new Map<string, string>();
  for (const entry of entries) {
    if ((counts.get(entry.base) ?? 0) > 1) {
      const occurrence = (seenBase.get(entry.base) ?? 0) + 1;
      seenBase.set(entry.base, occurrence);
      labels.set(
        entry.value,
        translate("monitor.lineDuplicateLabel", {
          name: entry.base,
          n: String(occurrence),
        }),
      );
    } else {
      labels.set(entry.value, entry.base);
    }
  }
  return labels;
}

/**
 * 实际线路展示（监控/任务详情、恢复提示、复制诊断共用）：
 * 统一经 `safeLineName` 脱敏并去掉末尾格式后缀（如 `FLV`），再交由 `lineText` 本地化；
 * 缺失或属于内部节点名（如 `t11`）时返回中性的「线路名称未知 / Line name unavailable」，不伪称自动。
 */
export function formatActualLineLabel(
  rawLine: string | null | undefined,
  translate: (key: string) => string,
  localizeLine: (value: string) => string,
): string {
  const safe = safeMonitorLineName(rawLine);
  if (!safe) return translate("monitor.lineNameUnavailable");
  return localizeLine(safe).trim() || safe;
}

/** 给监控诊断复制文本追加当前/最近规格、目标画质及报告行（仅在有值时附加）。 */
export function appendMonitorDiagnostics(
  baseLines: readonly string[],
  extras: {
    specEntry?: { label: string; value: string } | null;
    targetQualityEntry?: { label: string; value: string } | null;
    reportLabel?: string | null;
    reportLines?: readonly string[] | null;
  },
): string {
  const lines = [...baseLines];
  const specValue = trimmedOrNull(extras.specEntry?.value);
  if (extras.specEntry?.label && specValue) {
    lines.push(`${extras.specEntry.label}: ${specValue}`);
  }
  const targetValue = trimmedOrNull(extras.targetQualityEntry?.value);
  if (extras.targetQualityEntry?.label && targetValue) {
    lines.push(`${extras.targetQualityEntry.label}: ${targetValue}`);
  }
  const reportText = (extras.reportLines ?? [])
    .map((line) => line.trim())
    .filter(Boolean);
  if (extras.reportLabel && reportText.length > 0) {
    lines.push(`${extras.reportLabel}: ${reportText.join(" | ")}`);
  }
  return lines.join("\n");
}
