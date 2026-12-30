import { create } from "zustand";
import { appCheckUpdate, isTauri, type UpdateCheckResult, type UpdateRoute } from "../../lib/ipc";

export function preference(key: string, value?: string): string {
  try {
    if (value !== undefined) localStorage.setItem("omnirec.update." + key, value);
    return localStorage.getItem("omnirec.update." + key) ?? "";
  } catch { return ""; }
}

const saved = preference("route");
const minute = 60000;
const day = 1440 * minute;

function scheduleRetry(now: number, delayMinutes: number) {
  preference("checked", "");
  preference("retry", String(now + delayMinutes * minute));
}

export function updateBusy(downloading: boolean, installing: boolean, discarding: boolean) {
  return downloading || installing || discarding;
}
interface UpdateState {
  result: UpdateCheckResult | null;
  checking: boolean;
  open: boolean;
  busy: boolean;
  route: UpdateRoute;
  automatic: boolean;
  status: string;
}

export const useUpdates = create<UpdateState>(() => ({
  result: null, checking: false, open: false, busy: false,
  route: saved === "proxy" || saved === "auto" ? saved : "github",
  automatic: preference("automatic") !== "off", status: "",
}));

export function showUpdates(open = true) {
  useUpdates.setState({ open });
  if (open && !useUpdates.getState().result) void checkUpdates(true).catch(() => undefined);
}

export function deferUpdate(version: string, skip: boolean) {
  preference("resume", "");
  preference("skip", skip ? version : "");
  preference("later", skip ? "" : String(Date.now() + day));
  useUpdates.setState({ status: "", open: false });
}

export async function checkUpdates(manual: boolean) {
  const { route, checking, busy, automatic } = useUpdates.getState();
  if (!isTauri() || checking || busy) return;
  const now = Date.now();
  const checked = Number(preference("checked"));
  const retry = Number(preference("retry"));
  const later = Number(preference("later"));
  const reminderDue = later > 0 && now >= later;
  // An intervening check must not move the reminder another day out.
  if (!manual && (!automatic || (!reminderDue && checked > 0 && now >= checked && now - checked < day)
    || (retry > now && retry - now <= 30 * minute))) return;
  useUpdates.setState({ checking: true });

  try {
    const result = await appCheckUpdate(route);
    const offline = result.source === "offline";
    const incomplete = offline || !!result.error || result.source === "cache";
    if (incomplete) scheduleRetry(now, offline ? 15 : 30);
    else {
      if (reminderDue) preference("later", "");
      preference("retry", "");
      preference("checked", String(now));
    }
    const skip = !manual && (preference("skip") === result.latestVersion || later > now);
    useUpdates.setState({ result });
    return skip || (!manual && incomplete) ? undefined : result;
  } catch (error) {
    scheduleRetry(now, 15);
    throw error;
  } finally {
    useUpdates.setState({ checking: false });
  }
}
