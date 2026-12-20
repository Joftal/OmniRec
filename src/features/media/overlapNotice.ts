export type OverlapRetainNotice =
  | { kind: "protected"; prev: number; next: number }
  | { kind: "unsafe"; prev: number; next: number };

/**
 * 手动切到下一段且本次未跳过重合时，只依据后端结构化复核结果（是否有
 * 已确认重合、是否因弹幕保护不可跳过）决定展示原因；不解析任何提示文案。
 */
export function resolveRetainNotice(input: {
  manualNext: boolean;
  /** 自动切段后同样只依据后端结构化复核解释保留原因。 */
  autoNext?: boolean;
  variant: "main" | "source" | "burn";
  skippedMs: number;
  confirmedOverlap: boolean;
  chatProtected: boolean;
  prevClip: number;
  nextClip: number;
}): OverlapRetainNotice | null {
  if ((!input.manualNext && !input.autoNext) || input.variant !== "main" || input.skippedMs > 0) return null;
  if (!input.confirmedOverlap) return null;
  return {
    kind: input.chatProtected ? "protected" : "unsafe",
    prev: input.prevClip,
    next: input.nextClip,
  };
}
