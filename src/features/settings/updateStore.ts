import { create } from "zustand";
import { appCheckUpdate, isTauri, type UpdateCheckResult, type UpdateRoute } from "../../lib/ipc";

export function preference(key: string, value?: string): string {
  try {
    if (value !== undefined) localStorage.setItem("omnirec.update." + key, value);
    return localStorage.getItem("omnirec.update." + key) ?? "";
  } catch { return ""; }
}

const saved = preference("route");
const day = 86400000;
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
  preference(skip ? "skip" : "later", skip ? version : String(Date.now() + day));
  showUpdates(false);
}

export async function checkUpdates(manual: boolean) {
  const { route, checking, busy, automatic } = useUpdates.getState();
  if (!isTauri() || checking || busy) return;
  const now = Date.now();
  if (!manual && (!automatic || now - Number(preference("checked")) < day)) return;
  useUpdates.setState({ checking: true });
  preference("checked", String(now));
  try {
    const result = await appCheckUpdate(route);
    const skip = !manual && (preference("skip") === result.latestVersion || Number(preference("later")) > now);
    useUpdates.setState({ result: skip ? { ...result, hasUpdate: false } : result });
    return skip ? undefined : result;
  } finally {
    useUpdates.setState({ checking: false });
  }
}
