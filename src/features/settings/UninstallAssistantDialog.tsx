import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import {
  AlertTriangle,
  CheckCircle2,
  FolderSearch,
  Loader2,
  Lock,
  LogOut,
  RefreshCw,
  Trash2,
} from "lucide-react";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { Button, StatusBadge, Switch, cx } from "../../components/ui/Controls";
import {
  appUninstallExecute,
  appUninstallPreview,
  closeQuitNow,
  describeError,
  isTauri,
  type UninstallPreview,
  type UninstallResult,
} from "../../lib/ipc";
import { useNotify } from "../../lib/notify";

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let idx = 0;
  while (value >= 1024 && idx < units.length - 1) {
    value /= 1024;
    idx += 1;
  }
  return `${idx === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[idx]}`;
}

export interface UninstallAssistantDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}

export default function UninstallAssistantDialog({
  open,
  onOpenChange,
}: UninstallAssistantDialogProps) {
  const { t } = useTranslation();
  const notify = useNotify();

  const [preview, setPreview] = useState<UninstallPreview | null>(null);
  const [loading, setLoading] = useState(false);
  const [purgeData, setPurgeData] = useState(false);
  const [revealApp, setRevealApp] = useState(true);
  const [executing, setExecuting] = useState(false);
  const [result, setResult] = useState<UninstallResult | null>(null);
  const [error, setError] = useState<string | null>(null);

  const loadPreview = useCallback(async () => {
    if (!isTauri()) return;
    setLoading(true);
    setError(null);
    try {
      const next = await appUninstallPreview();
      setPreview(next);
    } catch (err) {
      setError(describeError(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (!open) {
      setPurgeData(false);
      setRevealApp(true);
      setResult(null);
      setError(null);
      return;
    }
    void loadPreview();
  }, [loadPreview, open]);

  const activeTasksCount = preview?.activeTasks.length ?? 0;
  const blocked = activeTasksCount > 0;
  const plannedBytes =
    (preview?.cacheBytes ?? 0) +
    (preview?.logBytes ?? 0) +
    (purgeData ? preview?.profileBytes ?? 0 : 0);

  const handleExecute = useCallback(async () => {
    if (executing || blocked || !isTauri()) return;
    setExecuting(true);
    setError(null);
    try {
      const res = await appUninstallExecute(purgeData, revealApp);
      setResult(res);
      notify.success(t("settings.uninstallDoneToast"));
    } catch (err) {
      const message = describeError(err);
      setError(message);
      notify.error(message);
    } finally {
      setExecuting(false);
    }
  }, [blocked, executing, notify, purgeData, revealApp, t]);

  const handleQuit = useCallback(async () => {
    if (!isTauri()) return;
    try {
      await closeQuitNow();
    } catch (err) {
      notify.error(describeError(err));
    }
  }, [notify]);

  const title = result
    ? t("settings.uninstallDoneTitle")
    : t("settings.uninstallTitle");
  const description = result
    ? t("settings.uninstallDoneSub")
    : t(purgeData ? "settings.uninstallSubPurge" : "settings.uninstallSubSafe");

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next && executing) return;
        onOpenChange(next);
      }}
    >
      <DialogContent title={title} description={description} size="md">
        {result ? (
          <div className="space-y-4">
            <div className="flex flex-col items-center gap-2 rounded-panel border border-line bg-canvas px-5 py-5 text-center">
              <span className="flex h-10 w-10 items-center justify-center rounded-full border border-ok/30 bg-ok/10 text-ok">
                <CheckCircle2 className="h-5 w-5" aria-hidden />
              </span>
              <div className="text-strong font-semibold text-ink">
                {t("settings.uninstallFreedSummary", { size: formatBytes(result.freedBytes) })}
              </div>
              <p className="max-w-md text-caption leading-relaxed text-muted">
                {t(
                  result.purgedProfile
                    ? "settings.uninstallDoneDescPurged"
                    : "settings.uninstallDoneDescSafe",
                )}
              </p>
            </div>

            <div className="space-y-2 rounded-panel border border-line bg-surface p-3.5 text-body text-ink-soft">
              <div className="flex items-center gap-2 text-caption font-semibold text-ink">
                <FolderSearch className="h-4 w-4 text-accent-text" aria-hidden />
                <span>{t("settings.uninstallNextStepTitle")}</span>
              </div>
              <p className="text-caption leading-relaxed text-muted">
                {t(
                  result.revealedApp && result.appBundlePath
                    ? "settings.uninstallNextStepRevealed"
                    : "settings.uninstallNextStepManual",
                )}
              </p>
              {result.appBundlePath ? (
                <div className="truncate rounded-card border border-line bg-canvas px-2.5 py-1.5 font-mono text-micro text-faint">
                  {result.appBundlePath}
                </div>
              ) : null}
            </div>

            <div className="flex items-center justify-end gap-2 border-t border-line pt-3">
              <Button size="md" variant="secondary" onClick={() => onOpenChange(false)}>
                {t("settings.aboutCreditsClose")}
              </Button>
              <Button size="md" variant="danger" onClick={() => void handleQuit()}>
                <LogOut className="h-3.5 w-3.5" aria-hidden />
                <span>{t("settings.uninstallQuitApp")}</span>
              </Button>
            </div>
          </div>
        ) : (
          <div className="space-y-3.5">
            {error ? (
              <div className="rounded-card border border-rec/35 bg-rec/10 px-3 py-2 text-caption text-rec">
                {error}
              </div>
            ) : null}

            {/* Active Tasks Blocker */}
            {blocked ? (
              <div className="flex items-start justify-between gap-3 rounded-card border border-rec/35 bg-rec/10 px-3 py-2.5 text-caption text-rec">
                <div className="flex items-start gap-2">
                  <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" aria-hidden />
                  <div className="leading-relaxed">
                    {t("settings.uninstallBlockedActiveTasks", { count: activeTasksCount })}
                  </div>
                </div>
                <Button
                  size="sm"
                  variant="secondary"
                  loading={loading}
                  onClick={() => void loadPreview()}
                >
                  <RefreshCw className="h-3 w-3" aria-hidden />
                  <span>{t("settings.aboutRetryCheck")}</span>
                </Button>
              </div>
            ) : null}

            {loading && !preview ? (
              <div className="flex items-center gap-2 rounded-panel border border-line bg-canvas px-4 py-6 text-body text-muted">
                <Loader2 className="h-4 w-4 animate-spin" aria-hidden />
                <span>{t("settings.uninstallScanning")}</span>
              </div>
            ) : preview ? (
              <>
                {/* Scheme A 2-Column Diff Grid */}
                <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
                  <div className="rounded-panel border border-line bg-canvas p-3">
                    <div className="mb-2 flex items-center justify-between gap-2">
                      <span className="text-caption font-semibold text-rec">
                        {t("settings.uninstallWillClean")}
                      </span>
                      <span className="font-mono text-meta font-semibold text-ink">
                        {formatBytes(plannedBytes)}
                      </span>
                    </div>
                    <ul className="space-y-1.5 text-caption text-muted">
                      <li className="flex items-center justify-between gap-2">
                        <span>{t("settings.uninstallItemCache")}</span>
                        <span className="font-mono text-meta text-faint">
                          {formatBytes(preview.cacheBytes)}
                        </span>
                      </li>
                      <li className="flex items-center justify-between gap-2">
                        <span>{t("settings.uninstallItemLogs")}</span>
                        <span className="font-mono text-meta text-faint">
                          {formatBytes(preview.logBytes)}
                        </span>
                      </li>
                      {purgeData ? (
                        <li className="flex items-center justify-between gap-2 font-medium text-rec">
                          <span>{t("settings.uninstallItemProfile")}</span>
                          <span className="font-mono text-meta">
                            {formatBytes(preview.profileBytes)}
                          </span>
                        </li>
                      ) : null}
                    </ul>
                  </div>

                  <div className="rounded-panel border border-line bg-canvas p-3">
                    <div className="mb-2 flex items-center justify-between gap-2">
                      <span className="text-caption font-semibold text-ok">
                        {t("settings.uninstallWillKeep")}
                      </span>
                      <StatusBadge size="sm" tone="ok">
                        {t("settings.uninstallSafeBadge")}
                      </StatusBadge>
                    </div>
                    <ul className="space-y-1.5 text-caption text-muted">
                      <li className="font-semibold text-ink">
                        {t("settings.uninstallKeepMedia")}
                      </li>
                      {purgeData ? (
                        <li>{t("settings.uninstallKeepForeign")}</li>
                      ) : (
                        <>
                          <li>{t("settings.uninstallKeepProfile")}</li>
                          <li>{t("settings.uninstallKeepSettings")}</li>
                        </>
                      )}
                    </ul>
                  </div>
                </div>

                {/* Locked Media Folder Guarantee */}
                <div className="flex items-center justify-between gap-3 rounded-card border border-ok/30 bg-ok/10 px-3 py-2">
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-1.5 text-caption font-semibold text-ok">
                      <Lock className="h-3.5 w-3.5 shrink-0" aria-hidden />
                      <span>{t("settings.uninstallMediaLockedLabel")}</span>
                    </div>
                    <div className="mt-0.5 truncate font-mono text-micro text-ink-soft">
                      {preview.mediaRoot}
                    </div>
                  </div>
                  <StatusBadge size="sm" tone="ok">
                    {t("settings.uninstallNeverDelete")}
                  </StatusBadge>
                </div>

                {/* Opt-In Profile Purge Toggle */}
                <div
                  className={cx(
                    "flex items-start justify-between gap-3 rounded-panel border px-3.5 py-3 transition-colors",
                    purgeData
                      ? "border-rec/40 bg-rec/10"
                      : "border-line bg-surface",
                  )}
                >
                  <div className="min-w-0 flex-1">
                    <div
                      className={cx(
                        "text-body font-semibold",
                        purgeData ? "text-rec" : "text-ink",
                      )}
                    >
                      {t("settings.uninstallPurgeToggleTitle")}
                    </div>
                    <p className="mt-0.5 text-caption leading-relaxed text-muted">
                      {t("settings.uninstallPurgeToggleDesc")}
                    </p>
                  </div>
                  <Switch
                    checked={purgeData}
                    onChange={setPurgeData}
                    label={t("settings.uninstallPurgeToggleTitle")}
                  />
                </div>

                {/* Reveal in Finder Option */}
                {preview.appBundlePath ? (
                  <div className="flex items-center justify-between gap-3 rounded-card border border-line bg-canvas px-3.5 py-2.5">
                    <div className="min-w-0 flex-1">
                      <div className="text-caption font-medium text-ink">
                        {t("settings.uninstallRevealBundle")}
                      </div>
                      <div className="truncate font-mono text-micro text-faint">
                        {preview.appBundlePath}
                      </div>
                    </div>
                    <Switch
                      checked={revealApp}
                      onChange={setRevealApp}
                      label={t("settings.uninstallRevealBundle")}
                    />
                  </div>
                ) : null}
              </>
            ) : null}

            {/* Footer actions */}
            <div className="flex items-center justify-end gap-2 border-t border-line pt-3">
              <Button
                size="md"
                variant="secondary"
                disabled={executing}
                onClick={() => onOpenChange(false)}
              >
                {t("settings.uninstallCancel")}
              </Button>
              <Button
                size="md"
                variant="danger"
                disabled={loading || blocked || !preview}
                loading={executing}
                loadingLabel={t("settings.uninstallExecuting")}
                onClick={() => void handleExecute()}
              >
                <Trash2 className="h-3.5 w-3.5" aria-hidden />
                <span>
                  {t(
                    purgeData
                      ? "settings.uninstallConfirmPurge"
                      : "settings.uninstallConfirmSafe",
                  )}
                </span>
              </Button>
            </div>
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}
