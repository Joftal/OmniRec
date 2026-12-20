import type { PostResult } from "../../lib/bindings/PostResult";

export function mergeNotice(
  base: string,
  result: Pick<PostResult, "message" | "overlapMessage" | "warning">,
) {
  const notes = [result.overlapMessage, result.message].map((line) => line?.trim()).filter(Boolean);
  return { text: [base, ...notes].join(" "), warning: result.warning?.trim() || null };
}
