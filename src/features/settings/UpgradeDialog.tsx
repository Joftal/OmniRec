import { useCallback, useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  AlertTriangle,
  ArrowRight,
  CheckCircle2,
  Download,
  ArrowUpRight,
  Loader2,
  RefreshCw,
} from "lucide-react";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { Button, StatusBadge, cx } from "../../components/ui/Controls";
import {
  activeTasks,
  appDownloadUpdate,
  describeError,
  isTauri,
  onUpdateDownloadProgress,
  type ReleaseEntry,
  type UpdateCheckResult,
  type UpdateDownloadProgress,
  type UpdateDownloadResult,
} from "../../lib/ipc";
import { useNotify } from "../../lib/notify";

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
  open,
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

  const [taskCount, setTaskCount] = useState<number | null>(null);
  const [downloading, setDownloading] = useState(false);
  const [progress, setProgress] = useState<UpdateDownloadProgress | null>(null);
  const [downloadDone, setDownloadDone] = useState<UpdateDownloadResult | null>(null);
  const [downloadError, setDownloadError] = useState<string | null>(null);

  const latestVersion = updateResult?.latestVersion || null;
  const offline = !updateResult || updateResult.source === "offline";
  const hasUpdate = !offline && updateResult.hasUpdate && Boolean(latestVersion);
  const installerAsset = updateResult?.installerAsset ?? null;
  const changelogUrl = updateResult?.changelogUrl || CHANGELOG_SITE_URL;
  const releaseUrl = updateResult?.downloadUrl || GITHUB_RELEASES_URL;

  useEffect(() => {
    if (!open || !hasUpdate || checking) {
      setDownloadError(null);
      setDownloadDone(null);
      setTaskCount(null);
      return;
    }
    if (!isTauri()) return;
    let active = true;
    void activeTasks()
      .then((list) => {
        if (active) setTaskCount(list.length);
      })
      .catch(() => {
        if (active) setTaskCount(null);
      });
    let unlisten: (() => void) | null = null;
    void onUpdateDownloadProgress((ev) => {
      if (active) setProgress(ev);
    })
      .then((fn) => {
        if (active) unlisten = fn;
        else fn();
      })
      .catch((err) => {
        if (active) notify.warning(err);
      });
    return () => {
      active = false;
      unlisten?.();
    };
  }, [open, hasUpdate, checking, notify]);

  const handleDownloadInstaller = useCallback(async () => {
    if (!installerAsset || downloading || !isTauri()) return;
    setDownloading(true);
    setDownloadError(null);
    setDownloadDone(null);
    setProgress({
      fileName: installerAsset.name,
      downloadedBytes: 0,
      totalBytes: installerAsset.size > 0 ? installerAsset.size : null,
      stage: "downloading",
    });
    try {
      const res = await appDownloadUpdate(installerAsset.downloadUrl);
      setDownloadDone(res);
    } catch (err) {
      const message = describeError(err);
      setDownloadError(message);
      notify.error(message);
    } finally {
      setDownloading(false);
    }
  }, [downloading, installerAsset, notify]);

  const percent = useMemo(() => {
    if (!progress) return 0;
    if (progress.stage === "done" || progress.stage === "opening") return 100;
    if (progress.totalBytes && progress.totalBytes > 0) {
      return Math.min(100, Math.round((progress.downloadedBytes / progress.totalBytes) * 100));
    }
    return 0;
  }, [progress]);

  const showReleaseLink = hasUpdate && !installerAsset;
  const recheckLabel = t(offline ? "settings.aboutRetryCheck" : "settings.aboutCheckUpdate");

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next && downloading) return;
        onOpenChange(next);
      }}
    >
      <DialogContent
        size={hasUpdate ? "md" : "sm"}
        title={t(hasUpdate ? "settings.upgradeDialogTitle" : "settings.aboutChangelogLink")}
        aria-describedby={undefined}
      >
        <div className="space-y-4">
          <div className="flex flex-wrap items-center gap-2 rounded-panel bg-canvas px-3 py-2">
            <span className="wrap-anywhere font-mono text-heading font-semibold">v{currentVersion}</span>
            {hasUpdate && (
              <>
                <ArrowRight size={15} className="text-muted" aria-hidden />
                <span className="wrap-anywhere font-mono text-heading font-semibold text-accent-text">
                  v{latestVersion}
                </span>
              </>
            )}
            <span
              className="ml-auto text-caption text-muted"
              title={offline ? undefined : sourceLabel(updateResult.source)}
            >
              {t(hasUpdate ? "settings.upgradeBadgeAvailable" : "settings.aboutCurrentVersion")}
            </span>
            <Button
              size="sm"
              variant="ghost"
              title={recheckLabel}
              aria-label={recheckLabel}
              disabled={downloading || checking}
              onClick={() => void onRecheck()}
            >
              <RefreshCw size={14} className={cx(checking && "animate-spin")} aria-hidden />
            </Button>
          </div>

          {/* Active recording / post-processing guard banner */}
          {hasUpdate && !checking && taskCount !== 0 ? (
            <div className="flex items-start gap-2.5 rounded-card border border-warn/35 bg-warn/10 px-3 py-2.5 text-caption text-warn">
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden />
              <div className="min-w-0 flex-1 leading-relaxed">
                {taskCount === null
                  ? t("settings.upgradeWaitForTasks")
                  : t("settings.upgradeActiveTasksWarning", { count: taskCount })}
              </div>
            </div>
          ) : null}

          {checking ? (
            <p className="flex items-center gap-2 text-body text-muted" role="status">
              <Loader2 size={14} className="animate-spin" aria-hidden />
              {t("settings.aboutCheckingUpdate")}
            </p>
          ) : offline ? (
            <p className="text-body text-muted">{t("settings.aboutChangelogOffline")}</p>
          ) : (
            <ReleaseNotes result={updateResult} onOpenExternal={onOpenExternal} />
          )}

          {hasUpdate && (
            <p className="text-caption leading-relaxed text-muted">
              {t(isMac ? "settings.upgradeDialogDescMac" : "settings.upgradeDialogDescWin")}
              {" "}{t("settings.upgradeDataPreserved")}
            </p>
          )}

          {/* In-app download progress / completion */}
          {downloading && progress ? (
            <div className="space-y-2 rounded-card border border-line bg-surface p-3">
              <div className="flex items-center justify-between gap-2 text-caption">
                <span className="truncate font-medium text-ink">
                  {progress.stage === "opening"
                    ? t("settings.upgradeOpeningInstaller")
                    : t("settings.upgradeDownloading", { file: progress.fileName })}
                </span>
                <span className="shrink-0 font-mono font-semibold text-ink">
                  {progress.totalBytes
                    ? `${percent}% · ${formatBytes(progress.downloadedBytes)} / ${formatBytes(progress.totalBytes)}`
                    : formatBytes(progress.downloadedBytes)}
                </span>
              </div>
              <div className="h-1.5 overflow-hidden rounded-full bg-raised">
                <div
                  className="h-full rounded-full bg-accent transition-all duration-150"
                  style={{ width: `${Math.max(4, percent)}%` }}
                />
              </div>
            </div>
          ) : null}

          {downloadError ? (
            <div className="rounded-card border border-rec/35 bg-rec/10 px-3 py-2 text-caption text-rec">
              {downloadError}
            </div>
          ) : null}

          {downloadDone ? (
            <div className="space-y-1.5 rounded-card border border-ok/30 bg-ok/10 px-3 py-2.5 text-caption text-ok">
              <div className="flex items-center gap-2 font-semibold">
                <CheckCircle2 className="h-4 w-4 shrink-0" aria-hidden />
                <span>
                  {downloadDone.opened
                    ? t(isMac ? "settings.upgradeReadyMac" : "settings.upgradeReadyWin")
                    : t("settings.upgradeOpenManually")}
                </span>
              </div>
              <div className="break-all font-mono text-micro opacity-85">
                {downloadDone.filePath}
              </div>
            </div>
          ) : null}

          <div className="flex flex-wrap items-center justify-between gap-2 border-t border-line pt-3">
            <button type="button" className={LINK} onClick={() => void onOpenExternal(changelogUrl)}>
              {t("settings.aboutFullChangelog")}
              <ArrowUpRight size={14} aria-hidden />
            </button>
            {showReleaseLink ? (
              <Button variant="primary" disabled={checking} onClick={() => void onOpenExternal(releaseUrl)}>
                {t("settings.aboutDownloadUpdate")}
                <ArrowUpRight size={14} aria-hidden />
              </Button>
            ) : (
              <button type="button" className={LINK} onClick={() => void onOpenExternal(GITHUB_RELEASES_URL)}>
                {t("settings.aboutAllInstallers")}
                <ArrowUpRight size={14} aria-hidden />
              </button>
            )}
            {hasUpdate && installerAsset && (
              <Button
                variant="primary"
                disabled={checking}
                loading={downloading}
                loadingLabel={t("settings.upgradeDownloadingShort")}
                title={installerAsset.name}
                onClick={() => void handleDownloadInstaller()}
              >
                <Download size={14} aria-hidden />
                {installerAsset.size > 0
                  ? t("settings.upgradeDownloadAssetSize", { size: formatBytes(installerAsset.size) })
                  : t("settings.upgradeDownloadAsset")}
              </Button>
            )}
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
