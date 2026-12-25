import type { BurnPreflight } from "../../lib/bindings/BurnPreflight";
import type { MediaItem } from "../../lib/bindings/MediaItem";
import type { PostResult } from "../../lib/bindings/PostResult";
import { isRetryCancellation } from "../../lib/retryCancellation.ts";
import type { MediaSpecInput } from "../recording/mediaSpecCore";

/** 合并结果通知统一分级：明确用户取消是 info，真实失败才是 error。 */
export function mergeFailureNotice(error: unknown): {
  level: "info" | "error";
  titleKey: "media.mergeCancelled" | "media.mergeFailed";
} {
  return isRetryCancellation(error)
    ? { level: "info", titleKey: "media.mergeCancelled" }
    : { level: "error", titleKey: "media.mergeFailed" };
}

type MediaItemSpecLike = Pick<
  MediaItem,
  "mediaKind" | "quality" | "videoWidth" | "videoHeight" | "outputMixedDimensions"
>;

type MediaGroupSpecLike = {
  primary: MediaItemSpecLike;
  clips: ReadonlyArray<Pick<MediaItem, "groupSpecMixed">>;
  clipCount: number;
  specsMixed?: boolean;
};

type MergeOutputSpecSource =
  | {
      width?: number | null;
      height?: number | null;
      mixedDimensions?: boolean | null;
    }
  | {
      videoWidth?: number | null;
      videoHeight?: number | null;
      mixedDimensions?: boolean | null;
    }
  | {
      outputWidth?: number | null;
      outputHeight?: number | null;
      mixedDimensions?: boolean | null;
    };

function positiveDimensionPair(
  width: number | null | undefined,
  height: number | null | undefined,
): { videoWidth: number | null; videoHeight: number | null } {
  if (
    typeof width === "number" &&
    typeof height === "number" &&
    Number.isFinite(width) &&
    Number.isFinite(height) &&
    width > 0 &&
    height > 0
  ) {
    return { videoWidth: width, videoHeight: height };
  }
  return { videoWidth: null, videoHeight: null };
}

/** 单段录像/成片规格映射：绝不映射整组 specsMixed，合并成片不冒充录制档位。 */
export function clipSpecInput(item: MediaItemSpecLike): MediaSpecInput {
  if (item.mediaKind === "merge") {
    return {
      mediaKind: "merge",
      quality: null,
      videoWidth: item.videoWidth ?? null,
      videoHeight: item.videoHeight ?? null,
      outputMixedDimensions:
        typeof item.outputMixedDimensions === "boolean" ? item.outputMixedDimensions : null,
    };
  }
  return {
    mediaKind: "recording",
    quality: item.quality ?? null,
    videoWidth: item.videoWidth ?? null,
    videoHeight: item.videoHeight ?? null,
  };
}

/**
 * 录像组卡规格映射：
 * - 合并成片或单段原片绝不映射 specsMixed；
 * - 多段原片仅在聚合结果 specsMixed === true 时返回“多段规格不一致”，不挑选第一段代表整组。
 */
export function groupSpecInput(group: MediaGroupSpecLike): MediaSpecInput {
  if (group.primary.mediaKind === "merge") return clipSpecInput(group.primary);
  if (group.clipCount <= 1 && group.clips.length <= 1) return clipSpecInput(group.primary);
  if (group.specsMixed === true) {
    return {
      mediaKind: "recording",
      quality: null,
      videoWidth: null,
      videoHeight: null,
      specsMixed: true,
    };
  }
  return {
    mediaKind: "recording",
    quality: group.primary.quality ?? null,
    videoWidth: group.primary.videoWidth ?? null,
    videoHeight: group.primary.videoHeight ?? null,
    specsMixed: false,
  };
}

/** 合并预览 / 合并完成结果 / 自动合并待办的输出规格映射，统一使用 mediaKind: "merge"。 */
export function mergeOutputSpecInput(
  source: MergeOutputSpecSource | null | undefined,
): MediaSpecInput {
  if (!source || typeof source !== "object") {
    return {
      mediaKind: "merge",
      quality: null,
      videoWidth: null,
      videoHeight: null,
      outputMixedDimensions: null,
    };
  }
  const rawWidth =
    "videoWidth" in source
      ? source.videoWidth
      : "outputWidth" in source
        ? source.outputWidth
        : "width" in source
          ? source.width
          : null;
  const rawHeight =
    "videoHeight" in source
      ? source.videoHeight
      : "outputHeight" in source
        ? source.outputHeight
        : "height" in source
          ? source.height
          : null;
  const { videoWidth, videoHeight } = positiveDimensionPair(rawWidth, rawHeight);
  return {
    mediaKind: "merge",
    quality: null,
    videoWidth,
    videoHeight,
    outputMixedDimensions:
      typeof source.mixedDimensions === "boolean" ? source.mixedDimensions : null,
  };
}

/** 烧录确认框输入规格：预检返回后以预检探测为准（含 probe_failed 置空），加载中先显示已持久化输入规格。 */
export function burnInputSpecInput(
  item: MediaItemSpecLike,
  preflight: Pick<BurnPreflight, "width" | "height"> | null | undefined,
): MediaSpecInput {
  const { videoWidth, videoHeight } = preflight
    ? positiveDimensionPair(preflight.width, preflight.height)
    : positiveDimensionPair(item.videoWidth, item.videoHeight);
  if (item.mediaKind === "merge") {
    return {
      mediaKind: "merge",
      quality: null,
      videoWidth,
      videoHeight,
      outputMixedDimensions:
        typeof item.outputMixedDimensions === "boolean" ? item.outputMixedDimensions : null,
    };
  }
  return {
    mediaKind: "recording",
    quality: item.quality ?? null,
    videoWidth,
    videoHeight,
  };
}

/** 转封装/后处理结果规格：保留输入来源类型，合并成片不冒充录制档位，尺寸以后端结果为准。 */
export function postResultSpecInput(
  item: Pick<MediaItemSpecLike, "mediaKind" | "quality" | "outputMixedDimensions">,
  result: Pick<PostResult, "videoWidth" | "videoHeight" | "mixedDimensions">,
): MediaSpecInput {
  const { videoWidth, videoHeight } = positiveDimensionPair(result.videoWidth, result.videoHeight);
  if (item.mediaKind === "merge") {
    return {
      mediaKind: "merge",
      quality: null,
      videoWidth,
      videoHeight,
      outputMixedDimensions:
        typeof result.mixedDimensions === "boolean"
          ? result.mixedDimensions
          : typeof item.outputMixedDimensions === "boolean"
            ? item.outputMixedDimensions
            : null,
    };
  }
  return {
    mediaKind: "recording",
    quality: item.quality ?? null,
    videoWidth,
    videoHeight,
  };
}

export function mergeNotice(
  base: string,
  result: Pick<PostResult, "message" | "overlapMessage" | "warning">,
  outputSpec?: string | null,
) {
  const spec = outputSpec?.trim() || null;
  const header = spec && !base.includes(spec) ? `${base} · ${spec}` : base;
  const notes = [result.overlapMessage, result.message]
    .map((line) => line?.trim())
    .filter((line): line is string => Boolean(line && line !== spec));
  return { text: [header, ...notes].join(" "), warning: result.warning?.trim() || null };
}

export type MergePreviewSummary = {
  removedMs?: number | null;
  retained?: number | null;
  /** 后端新字段：实际被去除的交界数。 */
  removedJoins?: number | null;
  /** 交界无法确认重合而保留完整内容的交界数。 */
  retainedOverlap?: number | null;
  /** 为保留独有弹幕而保留完整内容的交界数。 */
  retainedChat?: number | null;
  /** 无法确认安全画面切点而保留完整内容的交界数。 */
  retainedCut?: number | null;
};

function finiteCount(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value)
    ? Math.max(0, Math.floor(value))
    : 0;
}

/** 合并预览里无法核实/无法安全裁剪的交界提示；单处用完整句子，避免误解为整场失败。 */
export function mergeRetainedNotice(
  retained: number,
  translate: (key: string, params?: Record<string, string>) => string,
): string | null {
  const count = finiteCount(retained);
  if (count <= 0) return null;
  const key = count === 1 ? "media.mergeRetainedOne" : "media.mergeRetainedMany";
  return translate(key, { n: String(count) });
}

export type MergePreviewNoticeKind = "removed" | "overlap" | "chat" | "cut" | "retained";
export type MergePreviewNoticeEntry = {
  kind: MergePreviewNoticeKind;
  text: string;
};

/**
 * 合并预览的结构化说明项：供界面区分“已去除”（中性）与“保留完整内容”（提示色，不用错误色）。
 */
export function mergePreviewEntries(
  preview: MergePreviewSummary | null | undefined,
  translate: (key: string, params?: Record<string, string>) => string,
): MergePreviewNoticeEntry[] {
  if (!preview || typeof preview !== "object") return [];
  const hasBreakdown = [
    preview.removedJoins,
    preview.retainedOverlap,
    preview.retainedChat,
    preview.retainedCut,
  ].some((value) => typeof value === "number" && Number.isFinite(value));
  if (!hasBreakdown) {
    const fallback = mergeRetainedNotice(finiteCount(preview.retained), translate);
    return fallback ? [{ kind: "retained", text: fallback }] : [];
  }
  const entries: MergePreviewNoticeEntry[] = [];
  const pushCount = (
    kind: MergePreviewNoticeKind,
    value: unknown,
    oneKey: string,
    manyKey: string,
  ) => {
    const count = finiteCount(value);
    if (count <= 0) return;
    entries.push({
      kind,
      text: translate(count === 1 ? oneKey : manyKey, { n: String(count) }),
    });
  };
  pushCount(
    "removed",
    preview.removedJoins,
    "media.mergePreviewRemovedOne",
    "media.mergePreviewRemovedMany",
  );
  pushCount(
    "overlap",
    preview.retainedOverlap,
    "media.mergePreviewRetainedOverlapOne",
    "media.mergePreviewRetainedOverlapMany",
  );
  pushCount(
    "chat",
    preview.retainedChat,
    "media.mergePreviewRetainedChatOne",
    "media.mergePreviewRetainedChatMany",
  );
  pushCount(
    "cut",
    preview.retainedCut,
    "media.mergePreviewRetainedCutOne",
    "media.mergePreviewRetainedCutMany",
  );
  // 后端retained仅统计保留的交界，未分类余数不得扣除removedJoins，也不能误称弹幕保护。
  const unclassified = Math.max(
    0,
    finiteCount(preview.retained) -
      finiteCount(preview.retainedChat) -
      finiteCount(preview.retainedOverlap) -
      finiteCount(preview.retainedCut),
  );
  pushCount(
    "retained",
    unclassified,
    "media.mergeRetainedOne",
    "media.mergeRetainedMany",
  );
  return entries;
}

/**
 * 合并预览的逐项说明：区分实际去除、交界无法核实、独有弹幕保护、无法安全裁剪。
 * 后端尚未提供分类字段时回退到原来的 retained 汇总，避免旧接口丢提示。
 */
export function mergePreviewLines(
  preview: MergePreviewSummary | null | undefined,
  translate: (key: string, params?: Record<string, string>) => string,
): string[] {
  return mergePreviewEntries(preview, translate).map((entry) => entry.text);
}
