import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { AlertTriangle, ArrowRight, CheckCircle2, Download, ArrowUpRight, Loader2, RefreshCw } from "lucide-react";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { Button, Segmented, StatusBadge, Switch, cx } from "../../components/ui/Controls";
import {
  activeTasks, appCachedUpdate, appDiscardUpdate, appCancelUpdate, appDownloadUpdate, appInstallUpdate, appUpdateReady, describeError,
  isTauri, onUpdateDownloadProgress, openUrl,
  type ActiveTask, type ReleaseEntry, type UpdateCheckResult, type UpdateDownloadProgress, type UpdateRoute,
} from "../../lib/ipc";
import { useNotify } from "../../lib/notify";
import { version } from "../../../package.json";
import { checkUpdates, deferUpdate, preference, showUpdates, updateBusy, useUpdates } from "./updateStore";

export function UpdateCenter({ isMac, dirty, onTasks }: {
  isMac: boolean; dirty: () => boolean; onTasks: () => void;
}) {
  const { open, result, checking } = useUpdates();
  const { t } = useTranslation();
  const notify = useNotify();
  const tr = useRef(t);
  tr.current = t;
  useEffect(() => {
    if (!isTauri()) return;
    let live = true;
    let retry = 0;
    const ready = async () => {
      try {
        const status = await appUpdateReady();
        if (!live) return;
        if (status) preference("resume", "");
        if (status === "installed") notify.success(tr.current("settings.upgradeInstalled", { version }));
        else if (status) notify.warning(tr.current(status === "restored" ? "settings.upgradeRestored" : "settings.upgradeUnconfirmed"));
      } catch (err) {
        if (!live) return;
        if (++retry === 3) notify.error(err);
        readyTimer = window.setTimeout(() => void ready(), Math.min(10000, retry * 1000));
      }
    };
    let readyTimer = window.setTimeout(() => void ready(), 250);
    const run = async () => {
      const res = await checkUpdates(false);
      if (live && res?.hasUpdate) {
        notify.info(tr.current("settings.aboutUpdateAvailable", { version: res.latestVersion, current: version }));
      }
    };
    const startup = async () => {
      const saved = preference("resume");
      const store = useUpdates.getState();
      if (saved && !store.result && !store.checking && !store.busy) {
        const cached = await appCachedUpdate().catch(() => null);
        if (!live) return;
        if (cached && !useUpdates.getState().result && !useUpdates.getState().checking) {
          useUpdates.setState({ result: cached });
          return;
        }
      }
      await run();
    };
    const delay = window.setTimeout(() => void startup().catch(() => undefined), 9000);
    const timer = window.setInterval(() => void run().catch(() => undefined), 60000);
    return () => {
      live = false;
      window.clearTimeout(readyTimer);
      window.clearTimeout(delay);
      window.clearInterval(timer);
    };
  }, [notify]);
  return <UpgradeDialog open={open} onOpenChange={showUpdates} currentVersion={result?.currentVersion ?? version}
    isMac={isMac} updateResult={result} checking={checking} dirty={dirty} onTasks={onTasks}
    onRecheck={async () => { await checkUpdates(true); }}
    onOpenExternal={async (url) => { try { await openUrl(url); } catch (err) { notify.error(err); } }} />;
}

const CHANGELOG_SITE_URL = "https://joftal.github.io/OmniRec/";
const GITHUB_RELEASES_URL = "https://github.com/Joftal/OmniRec/releases";

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let idx = 0;
  while (value >= 1024 && idx < units.length - 1) {
    value /= 1024;
    idx += 1;
  }
  return `${idx === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[idx]}`;
}

function sourceLabel(source: string): string {
  switch (source) {
    case "jsdelivr":
      return "jsDelivr";
    case "gh-pages":
      return "GitHub Pages";
    case "github-api":
      return "GitHub API";
    default:
      return source;
  }
}

export interface UpgradeDialogProps {
  dirty: () => boolean;
  onTasks: () => void;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  currentVersion: string;
  isMac: boolean;
  updateResult: UpdateCheckResult | null;
  checking: boolean;
  onRecheck: () => Promise<void>;
  onOpenExternal: (url: string) => Promise<void>;
}

export default function UpgradeDialog({
  dirty, onTasks, open,
  onOpenChange,
  currentVersion,
  isMac,
  updateResult,
  checking,
  onRecheck,
  onOpenExternal,
}: UpgradeDialogProps) {
  const { t } = useTranslation();
  const notify = useNotify();

  const { automatic, route } = useUpdates();
  const [tasks, setTasks] = useState<ActiveTask[] | null>(null);
  const [downloading, setDownloading] = useState(false);
  const [progress, setProgress] = useState<UpdateDownloadProgress | null>(null);
  const [ticket, setTicket] = useState<{ id: string; version: string } | null>(null);
  const [installing, setInstalling] = useState(false);
  const [remind, setRemind] = useState(false);
  const [error, setError] = useState("");
  const [discarding, setDiscarding] = useState(false);
  const [paused, setPaused] = useState(false);
  const cancel = useRef<UpdateRoute | "pause" | null>(null);
  const active = useRef(false);
  const restored = useRef(false);
  const latest = updateResult?.latestVersion || "";
  const offline = !updateResult || updateResult.source === "offline";
  const available = !offline && updateResult.hasUpdate && !!latest;
  const asset = available ? updateResult.installerAsset : null;
  const ready = !!ticket;
  const replacement = ticket && asset && latest !== ticket.version;
  const displayed = ticket?.version ?? (available ? latest : "");
  const idle = tasks?.length === 0;
  const percent = progress?.totalBytes ? Math.min(100, Math.floor(progress.downloadedBytes * 100 / progress.totalBytes)) : 0;

  useEffect(() => {
    if (!isTauri()) return;
    let live = true;
    const subscription = onUpdateDownloadProgress((event) => {
      if (live && active.current) setProgress(event);
    });
    return () => { live = false; void subscription.then((stop) => stop()).catch(() => undefined); };
  }, []);

  useEffect(() => {
    if (ticket) return;
    setTasks(null); setProgress(null); setError(""); setRemind(false);
    setPaused(!!latest && preference("resume") === "pause:" + latest);
  }, [latest]);

  useEffect(() => {
    if (!ready || installing || (!open && !remind)) return;
    let live = true;
    let timer = 0;
    const refresh = async () => {
      const list = await activeTasks().catch(() => null);
      if (!live) return;
      setTasks(list);
      if (remind && list?.length === 0) {
        setRemind(false);
        notify.info(t("settings.upgradeReady"));
        onOpenChange(true);
      }
      timer = window.setTimeout(() => void refresh(), 1200);
    };
    void refresh();
    return () => { live = false; window.clearTimeout(timer); };
  }, [ready, installing, open, remind, notify, t, onOpenChange]);

  useEffect(() => {
    const status = installing ? t("settings.upgradeInstalling") : downloading ? t("settings.upgradeDownloadingShort") + " " + percent + "%"
      : remind ? t("settings.upgradeAwait") : ready ? t("settings.upgradeReady") : paused ? t("settings.upgradePaused") : "";
    useUpdates.setState({ status, busy: updateBusy(downloading, installing, discarding) });
  }, [downloading, installing, discarding, paused, percent, ready, remind, t]);

  const download = useCallback(async (initial: UpdateRoute) => {
    if (!asset || active.current || !isTauri() || useUpdates.getState().checking) return;
    active.current = true;
    useUpdates.setState({ busy: true });
    setDownloading(true); setError(""); setPaused(false); setTicket(null); setTasks(null); setRemind(false); setProgress(null);
    restored.current = true;
    preference("resume", latest);
    let line = initial;
    try {
      for (;;) {
        cancel.current = null;
        try {
          const response = await appDownloadUpdate(latest, line);
          if (!cancel.current) {
            setTicket({ id: response.ticket, version: latest });
            if (!useUpdates.getState().open) notify.success(t("settings.upgradeReady"));
            return;
          }
        } catch (err) {
          if (!cancel.current) throw err;
        }
        if (cancel.current === "pause") {
          setPaused(true);
          preference("resume", "pause:" + latest);
          return;
        }
        line = cancel.current;
      }
    } catch (err) {
      preference("resume", "pause:" + latest);
      setPaused(true);
      setError(describeError(err));
      if (!useUpdates.getState().open) notify.error(err);
    } finally {
      active.current = false;
      useUpdates.setState({ busy: false });
      setDownloading(false);
    }
  }, [latest, asset, notify, t]);

  useEffect(() => {
    if (!restored.current && asset && preference("resume") === latest) {
      restored.current = true;
      if (automatic) void download(route);
      else {
        setPaused(true);
        preference("resume", "pause:" + latest);
      }
    }
  }, [asset, latest, download, route, automatic]);

  function changeRoute(next: UpdateRoute) {
    if (route === next) return;
    preference("route", next);
    useUpdates.setState({ route: next });
    if (downloading) {
      cancel.current = next;
      void appCancelUpdate().catch(notify.error);
    } else if (!asset) void onRecheck().catch(notify.error);
  }

  async function discard() {
    if (installing || active.current || discarding) return;
    setDiscarding(true);
    try {
      await appDiscardUpdate();
      preference("resume", "");
      setTicket(null); setError(""); setTasks(null); setPaused(false); setRemind(false); setProgress(null);
    } catch (err) { setError(describeError(err)); }
    finally { setDiscarding(false); }
  }

  function defer(skip: boolean) {
    setPaused(false);
    deferUpdate(latest, skip);
  }

  async function install() {
    if (!ticket || !idle || installing || checking || discarding) return;
    if (dirty()) { setError(t("settings.upgradeDirty")); return; }
    setInstalling(true); setError("");
    try { await appInstallUpdate(ticket.id); }
    catch (err) {
      setInstalling(false);
      const list = await activeTasks().catch(() => null);
      setTasks(list);
      if (list?.length === 0) {
        setTicket(null); setPaused(true); setRemind(false);
        preference("resume", "pause:" + latest);
      }
      setError(describeError(err));
    }
  }

  return (
    <Dialog open={open} onOpenChange={(next) => { if (!installing) onOpenChange(next); }}>
      <DialogContent size={ready ? "sm" : "md"}
        title={t(ready ? "settings.upgradeReady" : available ? "settings.upgradeDialogTitle" : "settings.aboutChangelogLink")}
        aria-describedby={undefined}>
        <div className="space-y-4">
          <div className="flex flex-wrap items-center gap-2 rounded-panel bg-canvas px-3 py-2">
            <span className="font-mono text-heading font-semibold">v{currentVersion}</span>
            {displayed && <><ArrowRight size={15} className="text-muted" aria-hidden />
              <span className="font-mono text-heading font-semibold text-accent-text">v{displayed}</span></>}
            <span className="ml-auto text-caption text-muted" title={updateResult ? sourceLabel(updateResult.source) : ""}>
              {asset ? (isMac ? "macOS · arm64" : "Windows · x64") : t(available ? "settings.upgradeBadgeAvailable" : "settings.aboutCurrentVersion")}
            </span>
            {!installing && <Button variant="ghost" size="sm" aria-label={t("settings.aboutCheckUpdate")} disabled={downloading || checking || discarding}
              onClick={() => { setError(""); void onRecheck().catch(notify.error); }}>
              <RefreshCw size={14} className={cx(checking && "animate-spin")} aria-hidden />
            </Button>}
          </div>
          {ready ? (
            <div className="space-y-3">
              <p className="flex items-center gap-2 text-body font-medium text-ok"><CheckCircle2 size={16} />{t("settings.upgradeVerified")}</p>
              {replacement && <div className="space-y-2 rounded-card border border-line p-3 text-caption">
                <p>{t("settings.upgradeNewer", { version: latest })}</p>
                <Button size="sm" variant="ghost" disabled={checking || installing || discarding}
                  onClick={() => void download(route)}>{t("settings.upgradeReplace", { version: latest })}</Button>
              </div>}
              {!idle && <div className="space-y-2 rounded-card border border-warn/35 bg-warn/10 p-3 text-caption text-warn">
                <p className="flex items-start gap-2"><AlertTriangle size={16} className="shrink-0" />
                  {tasks ? t("settings.upgradeActiveTasksWarning", { count: tasks.length }) : t("settings.upgradeUnknown")}</p>
                <ul className="max-h-32 space-y-1 overflow-auto">{tasks?.map((task) =>
                  <li key={task.id} className="truncate">{task.title} · {task.detail || task.kind}</li>)}</ul>
                <Button size="sm" variant="ghost" onClick={() => { onOpenChange(false); onTasks(); }}>{t("settings.upgradeTasks")}</Button>
              </div>}
              <p className="text-caption leading-relaxed text-muted">{t("settings.upgradeRestartDesc")} {t("settings.upgradeDataPreserved")}</p>
            </div>
          ) : <>
            {checking ? <p role="status" className="flex items-center gap-2 text-body text-muted"><Loader2 className="animate-spin" size={15}/>{t("settings.aboutCheckingUpdate")}</p>
              : offline ? <p className="text-body text-muted">{t("settings.aboutChangelogOffline")}</p>
              : <ReleaseNotes result={updateResult} onOpenExternal={onOpenExternal} />}
            {available && <p className="text-caption leading-relaxed text-muted">
              {asset ? t("settings.upgradeWaitForTasks") : t(isMac ? "settings.upgradeDialogDescMac" : "settings.upgradeDialogDescWin")} {t("settings.upgradeDataPreserved")}
            </p>}
            <div className="space-y-2 rounded-panel border border-line p-3">
              <div className="flex items-center justify-between gap-2 text-caption text-muted">
                <span>{t("settings.upgradeRoute")}</span>
                <Segmented<UpdateRoute> ariaLabel={t("settings.upgradeRoute")} value={route} onChange={changeRoute}
                  items={[{ key: "github", label: "GitHub" }, { key: "auto", label: t("settings.upgradeAuto") }, { key: "proxy", label: "GH-Proxy" }].map((item) => ({...item, key: item.key as UpdateRoute, disabled: checking}))}/>
              </div>
              <p className="text-meta leading-relaxed text-muted">{t("settings.upgradeThirdParty")}</p>
              {downloading ? <div className="space-y-2" role="status">
                <div className="flex justify-between gap-2 text-caption">
                  <span>{t(progress?.stage === "preparing" ? "settings.upgradePreparing" : progress?.stage === "verifying" ? "settings.upgradeVerifying" : "settings.upgradeDownloadingShort")} · {progress?.route === "proxy" ? "GH-Proxy" : "GitHub"}</span>
                  <span className="font-mono">{percent}% · {formatBytes(progress?.downloadedBytes ?? 0)} / {formatBytes(asset?.size ?? 0)}</span>
                </div>
                <div className="h-1.5 overflow-hidden rounded-full bg-raised"><div className="h-full rounded-full bg-accent transition-all" style={{ width: percent + "%" }}/></div>
              </div> : <div className="flex items-center justify-between border-t border-line pt-2 text-caption">
                {t("settings.upgradeDaily")}
                <Switch label={t("settings.upgradeDaily")} checked={automatic} onChange={(next) => {
                  preference("automatic", next ? "on" : "off"); useUpdates.setState({ automatic: next });
                }}/>
              </div>}
            </div>
          </>}
          {!error && !offline && updateResult?.error && <p role="status" className="text-caption text-warn">{updateResult.error}</p>}
          {error && <p role="alert" className="wrap-anywhere rounded-card bg-rec/10 px-3 py-2 text-caption text-rec">{error}</p>}
          <div className="flex flex-wrap items-center justify-end gap-2 border-t border-line pt-3">
            {(ready || paused) && !downloading && !installing && <Button variant="ghost" disabled={discarding || checking} onClick={() => void discard()}>{t("settings.upgradeDiscard")}</Button>}
            {ready ? <>
              <Button variant="ghost" disabled={installing || discarding} onClick={() => {setRemind(false); onOpenChange(false);}}>{t("settings.upgradeLaterInstall")}</Button>
              {idle || installing ? <Button variant="primary" disabled={checking || discarding} loading={installing} loadingLabel={t("settings.upgradeInstalling")} onClick={() => void install()}>{replacement ? t("settings.upgradeInstallVersion", { version: ticket.version }) : t("settings.upgradeInstall")}</Button>
                : <Button variant="primary" onClick={() => {setRemind(!remind); onOpenChange(false);}}>{t(remind ? "settings.upgradeCancelRemind" : "settings.upgradeRemind")}</Button>}
            </> : downloading ? <>
              <Button variant="ghost" onClick={() => { cancel.current = "pause"; void appCancelUpdate().catch(notify.error); }}>{t("settings.upgradePause")}</Button>
              <Button variant="primary" onClick={() => onOpenChange(false)}>{t("settings.upgradeBackground")}</Button>
            </> : <>
              {available ? <>
                <Button variant="ghost" disabled={checking || discarding} onClick={() => defer(true)}>{t("settings.upgradeSkip")}</Button>
                <Button variant="ghost" disabled={checking || discarding} onClick={() => defer(false)}>{t("settings.upgradeLater")}</Button>
              </> : <button type="button" className={LINK} onClick={() => void onOpenExternal(updateResult?.changelogUrl || CHANGELOG_SITE_URL)}>{t("settings.aboutFullChangelog")}<ArrowUpRight size={13}/></button>}
              {asset ? <Button variant="primary" disabled={checking || discarding} onClick={() => void download(route)}>
                <Download size={14} aria-hidden />{paused || error ? t("settings.upgradeResume") : t("settings.upgradeDownloadAssetSize", {size:formatBytes(asset.size)})}
              </Button> : <Button variant={available ? "primary" : "ghost"} onClick={() => void onOpenExternal(updateResult?.downloadUrl || GITHUB_RELEASES_URL)}>
                {t(available ? "settings.aboutDownloadUpdate" : "settings.aboutAllInstallers")}<ArrowUpRight size={14}/>
              </Button>}
            </>}
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}

const LINK = "focus-ring inline-flex items-center gap-1 rounded-ctl py-1 text-field text-accent-text hover:underline";

function ReleaseNotes({
  result,
  onOpenExternal,
}: {
  result: UpdateCheckResult;
  onOpenExternal: UpgradeDialogProps["onOpenExternal"];
}) {
  const { t } = useTranslation();
  // 预发布版可能排在正式版前面，不能把它的说明当成待升级版本。
  const target = result.releases.find((entry) => entry.version === result.latestVersion);
  const history = result.releases.filter((entry) => entry !== target).slice(0, target ? 2 : 3);

  const renderNoteBadge = (kind: string) => {
    switch (kind) {
      case "feat":
        return (
          <StatusBadge size="sm" tone="accent">
            {t("settings.aboutTagFeat")}
          </StatusBadge>
        );
      case "fix":
        return (
          <StatusBadge size="sm" tone="ok">
            {t("settings.aboutTagFix")}
          </StatusBadge>
        );
      case "perf":
        return (
          <StatusBadge size="sm" tone="warn">
            {t("settings.aboutTagPerf")}
          </StatusBadge>
        );
      default:
        return <StatusBadge size="sm">{t("settings.aboutTagOther")}</StatusBadge>;
    }
  };

  function notes(release: ReleaseEntry) {
    return (
      <>
        {release.notes.length > 0 ? (
          <ul className="space-y-2 text-body leading-relaxed text-ink-soft">
            {release.notes.map((note, idx) => (
              <li key={idx} className="flex items-baseline gap-3">
                {renderNoteBadge(note.kind)}
                <span className="min-w-0 wrap-anywhere">{note.text}</span>
              </li>
            ))}
          </ul>
        ) : (
          <p className="text-body text-muted">{t("settings.aboutChangelogEmpty")}</p>
        )}
        {release.url && (
          <button type="button" className={LINK} onClick={() => void onOpenExternal(release.url)}>
            GitHub · v{release.version}
            <ArrowUpRight size={12} aria-hidden />
          </button>
        )}
      </>
    );
  }

  return (
    <div className="max-h-56 space-y-2 overflow-auto">
      {target ? (
        <>
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="text-body font-semibold">{t("settings.upgradeNotesHeading", { version: target.version })}</h3>
            {target.prerelease && <StatusBadge size="sm" tone="warn">{t("settings.aboutTagPrerelease")}</StatusBadge>}
            <span className="ml-auto text-caption text-faint">{target.publishedAt}</span>
          </div>
          {notes(target)}
        </>
      ) : (
        <p className="text-body text-muted">
          {t(result.latestVersion ? "settings.aboutChangelogEmpty" : "settings.upgradeDialogDescNoRelease")}
        </p>
      )}
      {history.map((release) => (
        <details key={release.version} className="border-t border-line pt-2">
          <summary className="focus-ring cursor-pointer text-field text-muted">
            v{release.version} {release.publishedAt}
            {release.prerelease && <StatusBadge size="sm" tone="warn" className="ml-2">{t("settings.aboutTagPrerelease")}</StatusBadge>}
          </summary>
          <div className="mt-2 space-y-2">{notes(release)}</div>
        </details>
      ))}
    </div>
  );
}
