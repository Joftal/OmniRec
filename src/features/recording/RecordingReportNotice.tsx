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
  className?: string;
};

function lineClassName(line: ReportLine, dark: boolean): string {
  if (line.kind === "summary") return dark ? "font-medium text-white/85" : "font-medium text-ink-soft";
  if (line.kind === "gap") return dark ? "text-player-warning/85" : "text-warn";
  if (line.kind === "pending") return "text-accent-text";
  return dark ? "text-white/55" : "text-muted";
}

/** 复用的录制结果说明块：只展示后端有记录的事实，没有报告时不占位。 */
export function RecordingReportNotice({
  report,
  variant = "light",
  detail = false,
  segments,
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
      className={cx(
        "rounded-card border px-3 py-2 text-caption leading-5",
        dark ? "border-white/10 bg-white/[0.04]" : "border-line bg-raised/40",
        className,
      )}
    >
      {segmentCount > 1 ? (
        <p className={cx("font-medium", dark ? "text-white/85" : "text-ink-soft", lines.length > 0 && "mb-0.5")}>
          {translate("recordingReport.savedSegments", { n: String(segmentCount) })}
        </p>
      ) : null}
      {lines.length > 0 ? (
        <div className="space-y-0.5">
          {lines.map((line, index) => (
            <p key={`${line.kind}-${index}`} className={cx("break-words", lineClassName(line, dark))}>
              {line.text}
            </p>
          ))}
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
