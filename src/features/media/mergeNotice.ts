import type { PostResult } from "../../lib/bindings/PostResult";

export function mergeNotice(
  base: string,
  result: Pick<PostResult, "message" | "overlapMessage" | "warning">,
) {
  const notes = [result.overlapMessage, result.message].map((line) => line?.trim()).filter(Boolean);
  return { text: [base, ...notes].join(" "), warning: result.warning?.trim() || null };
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

/**
 * 合并预览的逐项说明：区分实际去除、交界无法核实、独有弹幕保护、无法安全裁剪。
 * 后端尚未提供分类字段时回退到原来的 retained 汇总，避免旧接口丢提示。
 */
export function mergePreviewLines(
  preview: MergePreviewSummary | null | undefined,
  translate: (key: string, params?: Record<string, string>) => string,
): string[] {
  if (!preview || typeof preview !== "object") return [];
  const hasBreakdown = [
    preview.removedJoins,
    preview.retainedOverlap,
    preview.retainedChat,
    preview.retainedCut,
  ].some((value) => typeof value === "number" && Number.isFinite(value));
  if (!hasBreakdown) {
    const fallback = mergeRetainedNotice(finiteCount(preview.retained), translate);
    return fallback ? [fallback] : [];
  }
  const lines: string[] = [];
  const pushCount = (value: unknown, oneKey: string, manyKey: string) => {
    const count = finiteCount(value);
    if (count <= 0) return;
    lines.push(translate(count === 1 ? oneKey : manyKey, { n: String(count) }));
  };
  pushCount(preview.removedJoins, "media.mergePreviewRemovedOne", "media.mergePreviewRemovedMany");
  pushCount(
    preview.retainedOverlap,
    "media.mergePreviewRetainedOverlapOne",
    "media.mergePreviewRetainedOverlapMany",
  );
  pushCount(
    preview.retainedChat,
    "media.mergePreviewRetainedChatOne",
    "media.mergePreviewRetainedChatMany",
  );
  pushCount(
    preview.retainedCut,
    "media.mergePreviewRetainedCutOne",
    "media.mergePreviewRetainedCutMany",
  );
  if (lines.length === 0) {
    const fallback = mergeRetainedNotice(finiteCount(preview.retained), translate);
    if (fallback) lines.push(fallback);
  }
  return lines;
}
