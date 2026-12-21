import { useTranslation } from "react-i18next";
import { cx } from "../../components/ui/Controls";
import { formatCountdown, useSecondsLeft } from "../../lib/countdown";
import type { RoomStatus } from "../monitor/roomStatus";

export const STATUS_TEXT = {
  live: "text-live",
  recording: "text-rec",
  warning: "text-warn",
  processing: "text-accent-text",
  neutral: "text-muted",
};

export function StatusLabel({ status }: { status: RoomStatus }) {
  return (
    <span
      className={cx("min-w-0 wrap-anywhere text-body leading-4.5", STATUS_TEXT[status.tone])}
      title={status.detail}
    >
      {status.label}
    </span>
  );
}

export function WaitingRemaining({ deadlineMs, layout }: { deadlineMs: number; layout: "row" | "inline" }) {
  const { t } = useTranslation();
  const seconds = useSecondsLeft(deadlineMs);
  if (seconds === null) return null;
  const time = formatCountdown(seconds);
  return (
    <div className={cx(
      "tnum flex items-baseline justify-between gap-2 whitespace-nowrap text-caption text-muted",
      layout === "inline" && "ml-auto",
    )}>
      <span>{t("monitor.timeWaitRemaining")}</span>
      <span className="text-warn">{time}</span>
    </div>
  );
}
