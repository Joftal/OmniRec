import { useMemo } from "react";
import { PlatformBadge } from "../../components/ui/PlatformBadge";
import { Tooltip } from "../../components/arc/tooltip/tooltip";
import { buildSparkline, trendShape, type TrendView } from "./platformOverviewSampler.ts";

/** 平台图标复用现有 PlatformBadge；行内尺寸由本组件 className 调整，不复制图标实现。 */
export function PlatformMark({
  platform,
  size = "sm",
}: {
  platform: string;
  size?: "sm" | "md";
}) {
  return (
    <PlatformBadge
      platform={platform}
      size="md"
      className={size === "sm" ? "pov-platform-mark-sm" : "pov-platform-mark-md"}
    />
  );
}

/** 任务页平台趋势小图：真实观测折线 + 最新值；零值/单样本不用独立蓝点。 */
export function TrendSparkline({
  view,
  label,
}: {
  view: TrendView;
  label: string;
}) {
  const shape = trendShape(view);
  const geometry = useMemo(() => buildSparkline(view, 46, 22, 2), [view]);
  if (shape === "empty" || !geometry.latest) {
    return (
      <span className="text-caption text-faint" title={label}>
        —
      </span>
    );
  }
  if (shape === "flat") {
    return (
      <Tooltip content={label}>
        <span
          tabIndex={0}
          role="img"
          aria-label={label}
          className="focus-ring inline-flex h-6 w-[68px] shrink-0 items-center justify-end gap-1.5 rounded-ctl text-ink-soft"
        >
          <span aria-hidden="true" className="inline-block h-px w-3.5 shrink-0 bg-line-strong" />
          <span className="tnum text-caption font-medium">{view.latest ?? "—"}</span>
        </span>
      </Tooltip>
    );
  }
  const lastSegment = geometry.segments[geometry.segments.length - 1];
  const showLatestDot = Boolean(lastSegment && lastSegment.length > 1);
  return (
    <Tooltip content={label}>
      <span
        tabIndex={0}
        role="img"
        aria-label={label}
        className="focus-ring inline-flex h-6 w-[68px] shrink-0 items-center justify-end gap-1 rounded-ctl text-accent-text"
      >
        <svg
          width={46}
          height={22}
          viewBox="0 0 46 22"
          className="shrink-0 overflow-visible"
          aria-hidden="true"
        >
          {geometry.segments.map((segment, index) =>
            segment.length > 1 ? (
              <polyline
                key={`line-${index}`}
                points={segment
                  .map((point) => `${point.x.toFixed(1)},${point.y.toFixed(1)}`)
                  .join(" ")}
                fill="none"
                stroke="currentColor"
                strokeWidth={1.5}
                strokeLinejoin="round"
                strokeLinecap="round"
                vectorEffect="non-scaling-stroke"
              />
            ) : null,
          )}
          {geometry.segments.map((segment, index) =>
            segment.length === 1 ? (
              <line
                key={`single-${index}`}
                x1={(segment[0].x - 1.5).toFixed(1)}
                x2={(segment[0].x + 1.5).toFixed(1)}
                y1={segment[0].y.toFixed(1)}
                y2={segment[0].y.toFixed(1)}
                stroke="currentColor"
                strokeWidth={1.5}
                strokeLinecap="round"
              />
            ) : null,
          )}
          {showLatestDot && geometry.latest ? (
            <circle
              cx={geometry.latest.x}
              cy={geometry.latest.y}
              r={2}
              fill="currentColor"
            />
          ) : null}
        </svg>
        <span className="tnum text-meta font-medium text-ink-soft">
          {view.latest ?? "—"}
        </span>
      </span>
    </Tooltip>
  );
}
