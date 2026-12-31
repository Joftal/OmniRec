import { create } from "zustand";
import { appCachedUpdate, appCheckUpdate, isTauri, type UpdateCheckResult, type UpdateRoute } from "../../lib/ipc";

export function preference(key: string, value?: string): string {
  try {
    if (value !== undefined) localStorage.setItem("omnirec.update." + key, value);
    return localStorage.getItem("omnirec.update." + key) ?? "";
  } catch { return ""; }
}

const saved = preference("route");
const minute = 60000;
const day = 1440 * minute;

// 每次启动都应检查。检查间隔和失败退避只在本次运行内生效，提醒偏好仍跨启动保留。
let lastChecked: number | undefined;
let retryAt = 0;

function scheduleRetry(now: number, delayMinutes: number) {
  lastChecked = undefined;
  retryAt = now + delayMinutes * minute;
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

export function startUpdateChecks(onAvailable: (version: string) => void) {
  let live = true;
  let timer: ReturnType<typeof setInterval> | undefined;
  let stopWaiting: (() => void) | undefined;

  const run = async () => {
    const result = await checkUpdates(false).catch(() => undefined);
    if (live && result?.hasUpdate && result.latestVersion) onAvailable(result.latestVersion);
  };

  const startup = async () => {
    const saved = preference("resume");
    const { result, checking, busy } = useUpdates.getState();
    if (!saved || result || checking || busy) return run();

    const cached = await appCachedUpdate().catch(() => null);
    if (!live) return;
    const current = useUpdates.getState();
    if (!cached || current.result || current.checking || current.busy) return run();

    // 续传依赖缓存中的安装包，等下载结束再刷新版本。已暂停的下载可立即检查。
    const resuming = current.automatic && cached.installerAsset && saved === cached.latestVersion;
    if (resuming) {
      stopWaiting = useUpdates.subscribe((next, prev) => {
        if (prev.busy && !next.busy) {
          stopWaiting?.();
          void run();
        }
      });
    }
    useUpdates.setState({ result: cached });
    if (!resuming) await run();
  };

  // 从首次检查开始计时。每分钟只判断是否到期，兼顾休眠唤醒、提醒和失败重试。
  const delay = setTimeout(() => {
    timer = setInterval(run, minute);
    void startup();
  }, 9000);
  return () => {
    live = false;
    clearTimeout(delay);
    clearInterval(timer);
    stopWaiting?.();
  };
}

export async function checkUpdates(manual: boolean) {
  const { route, checking, busy, automatic } = useUpdates.getState();
  if (!isTauri() || checking || busy) return;
  const now = Date.now();
  const later = Number(preference("later"));
  const reminderDue = later > 0 && now >= later;
  if (!manual) {
    if (!automatic || (retryAt > now && retryAt - now <= 30 * minute)) return;
    // An intervening check must not move the reminder another day out.
    if (!reminderDue && lastChecked !== undefined && now >= lastChecked && now - lastChecked < day) return;
  }
  useUpdates.setState({ checking: true });

  try {
    const result = await appCheckUpdate(route);
    const offline = result.source === "offline";
    const incomplete = offline || !!result.error || result.source === "cache";
    if (incomplete) scheduleRetry(now, offline ? 15 : 30);
    else {
      if (reminderDue) preference("later", "");
      retryAt = 0;
      lastChecked = now;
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
