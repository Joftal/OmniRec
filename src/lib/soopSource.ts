import type { LineInfo } from "./bindings/LineInfo.ts";

// Only a resolved plan can establish the available choice. Ignore saved or unusable lines.
export function soopSourceHint(platform: string | undefined, lines?: readonly LineInfo[] | null) {
  if (platform !== "soop" || !lines) return null;
  const available = lines.filter(line =>
    line.name.trim() && !line.unavailableReason?.trim() && line.candidates > 0);
  if (!available.length) return null;
  if (new Set(available.map(line => line.lineId?.trim() || line.name.trim())).size > 1) return "soop.multipleLines";
  return available.length === 1 && available[0].candidates === 1 &&
    available[0].sourceFormat?.toLowerCase() === "hls" ? "soop.singleHls" : "soop.singleLine";
}
