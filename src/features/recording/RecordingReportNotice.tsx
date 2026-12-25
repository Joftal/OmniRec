import { useMemo } from "react";
import { useTranslation } from "react-i18next";
import { cx } from "../../components/ui/Controls";
import type { RecordingReport } from "../../lib/ipc";
import { lineText, qualityText } from "../../lib/platformText";
import { formatRecordingReport, type ReportLine } from "./recordingReport";
import { useRecordingReports } from "./useRecordingReports";

type NoticeProps = {
  report?: RecordingReport | null;
  variant?: "light" | "dark";
  /** 详情里展示同一交接的其他已确认变化。 */
  detail?: boolean;
  /** 大于 1 时补充“已保存 N 段”。 */
  segments?: number;
  /** 默认保留既有 warn/info 圆点；任务中心等无点界面可传 false。 */
  showDots?: boolean;
  className?: string;
};

function lineClassName(line: ReportLine, dark: boolean): string {
  if (line.kind === "summary") {
    return dark ? "font-medium text-white/90" : "font-medium text-ink-soft";
  }
  if (line.tone === "warn") {
    return dark ? "text-player-warning" : "text-warn";
  }
  if (line.tone === "info") {
    // 影院面板在浅色主题下仍为深底，不能直接使用浅色主题的 --c-accent-text。
    return dark ? "font-medium text-white/85" : "text-accent-text";
  }
  return dark ? "text-white/65" : "text-muted";
}

function lineDotClassName(line: ReportLine, dark: boolean): string | null {
  if (line.tone === "warn") return dark ? "bg-player-warning" : "bg-warn";
  if (line.tone === "info") return dark ? "bg-white/75" : "bg-accent-text";
  return null;
}

/** 复用的录制结果说明块：只展示后端有记录的事实，没有报告时不占位。 */
export function RecordingReportNotice({
  report,
  variant = "light",
  detail = false,
  segments,
  showDots = true,
  className,
}: NoticeProps) {
  const { t } = useTranslation();
  const translate = (key: string, params?: Record<string, string>) =>
    params ? t(key, params) : t(key);
  const lines = formatRecordingReport(report, translate, {
    detail,
    localizeQuality: (value) => qualityText(value),
    localizeLine: (value) => lineText(value),
  });
  const segmentCount =
    typeof segments === "number" && Number.isFinite(segments) ? Math.floor(segments) : 0;
  if (segmentCount <= 1 && lines.length === 0) return null;
  const dark = variant === "dark";
  return (
    <div
      role="status"
      className={cx(
        "min-w-0 rounded-card border text-caption",
        detail ? "px-3 py-2 leading-5" : "px-2.5 py-1.5 leading-snug",
        dark ? "border-white/10 bg-white/[0.04]" : "border-line bg-raised/40",
        className,
      )}
    >
      {segmentCount > 1 ? (
        <p
          className={cx(
            "min-w-0 break-words font-medium",
            dark ? "text-white/90" : "text-ink-soft",
            lines.length > 0 && (detail ? "mb-1" : "mb-0.5"),
          )}
        >
          {translate("recordingReport.savedSegments", { n: String(segmentCount) })}
        </p>
      ) : null}
      {lines.length > 0 ? (
        <div className={detail ? "space-y-1" : "space-y-0.5"}>
          {lines.map((line, index) => {
            const dotClass = showDots ? lineDotClassName(line, dark) : null;
            return (
              <div key={`${line.kind}-${index}`} className="flex min-w-0 items-start gap-1.5">
                {dotClass ? (
                  <span
                    aria-hidden="true"
                    className={cx(
                      "h-1.5 w-1.5 shrink-0 rounded-full",
                      detail ? "mt-[7px]" : "mt-[6px]",
                      dotClass,
                    )}
                  />
                ) : null}
                <p className={cx("min-w-0 flex-1 break-words", lineClassName(line, dark))}>
                  {line.text}
                </p>
              </div>
            );
          })}
        </div>
      ) : null}
    </div>
  );
}

/**
 * 详情抽屉等单处使用：挂载时才按当前 ID 查询，并在对应报告变化事件后刷新。
 */
export function SingleRecordingReport({
  id,
  anyEvent = true,
  ...props
}: Omit<NoticeProps, "report" | "variant"> & {
  id: string | null | undefined;
  variant?: "light" | "dark";
  anyEvent?: boolean;
}) {
  const ids = useMemo(() => (id ? [id] : []), [id]);
  const reports = useRecordingReports(ids, { anyEvent });
  const report = id ? reports[id] : undefined;
  return <RecordingReportNotice report={report} {...props} />;
}
