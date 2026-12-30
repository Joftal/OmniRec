import { useCallback, useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  AlertTriangle,
  ArrowRight,
  CheckCircle2,
  Download,
  ExternalLink,
  Loader2,
  RefreshCw,
  ShieldCheck,
} from "lucide-react";
import brandLogo from "../../../assets/icons/common/png/app-icon/omnirec-icon-512.png";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { Button, StatusBadge, cx } from "../../components/ui/Controls";
import {
  activeTasks,
  appDownloadUpdate,
  describeError,
  isTauri,
  onUpdateDownloadProgress,
  openUrl,
  type ActiveTask,
  type AppInfo,
  type ReleaseEntry,
  type UpdateCheckResult,
  type UpdateDownloadProgress,
  type UpdateDownloadResult,
} from "../../lib/ipc";
import { useNotify } from "../../lib/notify";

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
  info: AppInfo | null;
  updateResult: UpdateCheckResult | null;
  checking: boolean;
  onRecheck: () => Promise<void>;
}

export default function UpgradeDialog({
  open,
  onOpenChange,
  info,
  updateResult,
  checking,
  onRecheck,
}: UpgradeDialogProps) {
  const { t } = useTranslation();
  const notify = useNotify();

  const [tasks, setTasks] = useState<ActiveTask[]>([]);
  const [downloading, setDownloading] = useState(false);
  const [progress, setProgress] = useState<UpdateDownloadProgress | null>(null);
  const [downloadDone, setDownloadDone] = useState<UpdateDownloadResult | null>(null);
  const [downloadError, setDownloadError] = useState<string | null>(null);

  const isMac = useMemo(() => {
    if (info?.platform) return /mac|darwin/i.test(info.platform);
    return /Mac/i.test(navigator.platform || navigator.userAgent);
  }, [info?.platform]);

  const currentVersion = updateResult?.currentVersion || info?.version || "0.1.0";
  const latestVersion = updateResult?.latestVersion || null;
  const hasUpdate = Boolean(updateResult?.hasUpdate && latestVersion);
  const installerAsset = updateResult?.installerAsset ?? null;
  const downloadUrl = updateResult?.downloadUrl || GITHUB_RELEASES_URL;

  const targetRelease: ReleaseEntry | null = useMemo(() => {
    if (!updateResult?.releases?.length) return null;
    if (latestVersion) {
      const matched = updateResult.releases.find((r) => r.version === latestVersion);
      if (matched) return matched;
    }
    return updateResult.releases[0] ?? null;
  }, [latestVersion, updateResult]);

  useEffect(() => {
    if (!open) {
      setDownloadError(null);
      return;
    }
    if (!isTauri()) return;
    let active = true;
    void activeTasks()
      .then((list) => {
        if (active) setTasks(list);
      })
      .catch(() => {
        if (active) setTasks([]);
      });
    let unlisten: (() => void) | null = null;
    void onUpdateDownloadProgress((ev) => {
      if (active) setProgress(ev);
    }).then((fn) => {
      if (active) unlisten = fn;
      else fn();
    });
    return () => {
      active = false;
      unlisten?.();
    };
  }, [open]);

  const handleOpenExternal = useCallback(
    async (url: string) => {
      try {
        if (isTauri()) await openUrl(url);
        else window.open(url, "_blank", "noopener,noreferrer");
      } catch (err) {
        notify.error(describeError(err));
      }
    },
    [notify],
  );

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
      notify.success(t("settings.upgradeDownloadDoneToast"));
    } catch (err) {
      const message = describeError(err);
      setDownloadError(message);
      notify.error(message);
    } finally {
      setDownloading(false);
    }
  }, [downloading, installerAsset, notify, t]);

  const percent = useMemo(() => {
    if (!progress) return 0;
    if (progress.stage === "done" || progress.stage === "opening") return 100;
    if (progress.totalBytes && progress.totalBytes > 0) {
      return Math.min(100, Math.round((progress.downloadedBytes / progress.totalBytes) * 100));
    }
    return 0;
  }, [progress]);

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

  const noRelease = Boolean(
    updateResult && updateResult.source !== "offline" && !updateResult.latestVersion,
  );
  const title = hasUpdate
    ? t("settings.upgradeDialogTitleNew", { version: latestVersion })
    : t("settings.upgradeDialogTitle");

  const description = hasUpdate
    ? t(isMac ? "settings.upgradeDialogDescMac" : "settings.upgradeDialogDescWin")
    : noRelease
      ? t("settings.upgradeDialogDescNoRelease")
      : t("settings.upgradeDialogDescCurrent");

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next && downloading) return;
        onOpenChange(next);
      }}
    >
      <DialogContent title={title} description={description} size="md">
        <div className="space-y-3.5">
          {/* Scheme A Neo-Swiss Version Header Card */}
          <div className="flex items-center gap-3.5 rounded-panel border border-line bg-canvas p-3.5">
            <img
              src={brandLogo}
              alt="OmniRec"
              width={48}
              height={48}
              draggable={false}
              className="h-12 w-12 shrink-0 select-none object-contain"
            />
            <div className="min-w-0 flex-1">
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-mono text-strong font-bold text-ink">
                  v{currentVersion}
                </span>
                {hasUpdate && latestVersion ? (
                  <>
                    <ArrowRight className="h-3.5 w-3.5 text-faint" aria-hidden />
                    <span className="font-mono text-strong font-bold text-accent-text">
                      v{latestVersion}
                    </span>
                    <StatusBadge size="sm" tone="accent">
                      {t("settings.upgradeBadgeAvailable")}
                    </StatusBadge>
                  </>
                ) : updateResult?.source === "offline" ? (
                  <StatusBadge size="sm" tone="warn">
                    {t("settings.upgradeBadgeOffline")}
                  </StatusBadge>
                ) : noRelease ? (
                  <StatusBadge size="sm" tone="warn">
                    {t("settings.upgradeBadgeNoRelease")}
                  </StatusBadge>
                ) : (
                  <StatusBadge size="sm" tone="ok">
                    {t("settings.upgradeBadgeLatest")}
                  </StatusBadge>
                )}
              </div>
              <div className="mt-1 flex flex-wrap items-center gap-2 text-caption text-muted">
                {targetRelease?.publishedAt ? (
                  <span className="font-mono">{targetRelease.publishedAt}</span>
                ) : null}
                {updateResult?.source && updateResult.source !== "offline" ? (
                  <span className="rounded-badge border border-line bg-surface px-1.5 py-0.5 font-mono text-micro text-faint">
                    {sourceLabel(updateResult.source)}
                  </span>
                ) : null}
                {installerAsset ? (
                  <span className="truncate font-mono text-micro text-faint">
                    {installerAsset.name}
                  </span>
                ) : null}
              </div>
            </div>
          </div>

          {/* Active recording / post-processing guard banner */}
          {tasks.length > 0 ? (
            <div className="flex items-start gap-2.5 rounded-card border border-warn/35 bg-warn/10 px-3 py-2.5 text-caption text-warn">
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden />
              <div className="min-w-0 flex-1 leading-relaxed">
                {t("settings.upgradeActiveTasksWarning", { count: tasks.length })}
              </div>
            </div>
          ) : null}

          {/* Data preservation guarantee strip */}
          <div className="flex items-center justify-between gap-3 rounded-card border border-ok/30 bg-ok/10 px-3 py-2 text-caption font-medium text-ok">
            <span className="flex items-center gap-2">
              <ShieldCheck className="h-4 w-4 shrink-0" aria-hidden />
              <span>{t("settings.upgradeDataPreserved")}</span>
            </span>
            <span className="shrink-0 font-mono text-micro">
              {t("settings.upgradeAtomicBadge")}
            </span>
          </div>

          {/* Release notes box */}
          <div className="rounded-panel border border-line bg-canvas p-3">
            <div className="mb-2 flex items-center justify-between gap-2">
              <span className="text-caption font-semibold text-ink">
                {targetRelease
                  ? t("settings.upgradeNotesHeading", { version: targetRelease.version })
                  : t("settings.aboutChangelogTitle")}
              </span>
              {targetRelease?.url ? (
                <button
                  type="button"
                  onClick={() => void handleOpenExternal(targetRelease.url)}
                  className="focus-ring inline-flex items-center gap-1 text-caption font-medium text-accent-text hover:underline"
                >
                  <span>GitHub</span>
                  <ExternalLink className="h-3 w-3" aria-hidden />
                </button>
              ) : null}
            </div>
            {checking && !updateResult ? (
              <div className="flex items-center gap-2 py-4 text-body text-muted">
                <Loader2 className="h-4 w-4 animate-spin" aria-hidden />
                <span>{t("settings.aboutCheckingUpdate")}</span>
              </div>
            ) : targetRelease && targetRelease.notes.length > 0 ? (
              <ul className="max-h-48 space-y-1.5 overflow-y-auto pr-1 text-body leading-relaxed text-ink-soft">
                {targetRelease.notes.slice(0, 12).map((note, idx) => (
                  <li key={idx} className="flex items-baseline gap-2">
                    {renderNoteBadge(note.kind)}
                    <span>{note.text}</span>
                  </li>
                ))}
              </ul>
            ) : (
              <p className="py-2 text-body text-faint">
                {t(
                  updateResult?.source === "offline"
                    ? "settings.aboutChangelogOffline"
                    : "settings.aboutChangelogEmpty",
                )}
              </p>
            )}
          </div>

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
                  {t(isMac ? "settings.upgradeReadyMac" : "settings.upgradeReadyWin")}
                </span>
              </div>
              <div className="break-all font-mono text-micro opacity-85">
                {downloadDone.filePath}
              </div>
            </div>
          ) : null}

          {/* Platform upgrade guidance note */}
          <p className="text-caption leading-relaxed text-faint">
            {t(isMac ? "settings.upgradeFootnoteMac" : "settings.upgradeFootnoteWin")}
          </p>

          {/* Footer actions */}
          <div className="flex flex-wrap items-center justify-end gap-2 border-t border-line pt-3">
            {hasUpdate ? (
              <>
                <Button
                  size="md"
                  variant="ghost"
                  disabled={downloading}
                  onClick={() => onOpenChange(false)}
                >
                  {t("settings.upgradeLater")}
                </Button>
                <Button
                  size="md"
                  variant="secondary"
                  disabled={downloading}
                  onClick={() => void handleOpenExternal(downloadUrl)}
                >
                  <span>GitHub Releases</span>
                  <ExternalLink className="h-3.5 w-3.5" aria-hidden />
                </Button>
                {installerAsset ? (
                  <Button
                    size="md"
                    variant="primary"
                    loading={downloading}
                    loadingLabel={t("settings.upgradeDownloadingShort")}
                    onClick={() => void handleDownloadInstaller()}
                  >
                    <Download className="h-3.5 w-3.5" aria-hidden />
                    <span>
                      {installerAsset.size > 0
                        ? t("settings.upgradeDownloadAssetSize", {
                            size: formatBytes(installerAsset.size),
                          })
                        : t("settings.upgradeDownloadAsset")}
                    </span>
                  </Button>
                ) : null}
              </>
            ) : (
              <>
                <Button
                  size="md"
                  variant="secondary"
                  loading={checking}
                  loadingLabel={t("settings.aboutCheckingBtn")}
                  onClick={() => void onRecheck()}
                >
                  <RefreshCw className={cx("h-3.5 w-3.5", checking && "animate-spin")} aria-hidden />
                  <span>{t("settings.aboutCheckUpdate")}</span>
                </Button>
                <Button
                  size="md"
                  variant="secondary"
                  onClick={() => void handleOpenExternal(downloadUrl)}
                >
                  <span>GitHub Releases</span>
                  <ExternalLink className="h-3.5 w-3.5" aria-hidden />
                </Button>
                <Button size="md" variant="primary" onClick={() => onOpenChange(false)}>
                  {t("settings.aboutCreditsClose")}
                </Button>
              </>
            )}
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}
