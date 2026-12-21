import i18n from "../../i18n";
import { qualityText } from "../../lib/platformText";
import { formatMediaSpec, type MediaSpecInput } from "./mediaSpecCore";

export type { MediaSpecInput };

/**
 * 统一的画质/分辨率展示入口（供监控、任务、观看、媒体库、自动合并待办复用）。
 * - 仅 `specsMixed === true` 才显示“多段规格不一致”（`MediaItem` 仅聚合时显式传 `specsMixed: item.groupSpecMixed`）。
 * - 合并输出传 `mediaKind: "merge"` 并映射 `outputMixedDimensions`，不会冒充录制档位。
 */
export function mediaSpecLabel(spec: MediaSpecInput | null | undefined): string {
  return formatMediaSpec(
    spec,
    (key, params) => (params ? i18n.t(key, params) : i18n.t(key)),
    { localizeQuality: qualityText },
  );
}
