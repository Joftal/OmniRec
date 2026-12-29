import { useTranslation } from "react-i18next";
import type { MonitorStatus } from "../lib/bindings/MonitorStatus";
import type { RoomView } from "../lib/bindings/RoomView";

export function soopAccessText(access: RoomView["soopAccess"], t: ReturnType<typeof useTranslation>["t"]) {
  if (!access) return "";
  const label = (status: string) => {
    switch (status) {
      case "available": return t("soop.accessAvailable");
      case "denied": return t("soop.accessDenied");
      case "region": return t("soop.region");
      case "age": return t("soop.age");
      case "subscription": return t("soop.subscription");
      case "restricted": return t("soop.accessRestricted");
      case "login": return t("soop.accessLogin");
      case "password": return t("soop.accessPassword");
      default: return t("soop.accessUnknown");
    }
  };
  return t("soop.accessSummary", { watch: label(access[0]), record: label(access[1]) });
}

export function soopPeriodText(status: MonitorStatus | null | undefined, t: ReturnType<typeof useTranslation>["t"]) {
  const n = status?.plannedIntervalSecs;
  if (!n) return "";
  return status.soopBaseSecs && n > status.soopBaseSecs
    ? t("soop.budgetPeriod", { n, base: status.soopBaseSecs })
    : t("monitor.plannedInterval", { n });
}

export function SoopAccess({ access }: { access: RoomView["soopAccess"] }) {
  const { t } = useTranslation();
  if (!access) return null;
  const detail = soopAccessText(access, t);
  const blocked = access.some(v => v !== "available" && v !== "unknown");
  return <span className={blocked ? "block truncate text-caption text-warn" : "block truncate text-caption text-muted"}
    title={detail}>{detail}</span>;
}
