import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import {
  ArrowUpRight,
  Copy,
  FileText,
  FolderOpen,
  Layers,
  MessageSquareText,
} from "lucide-react";
import brandLogo from "../../../assets/icons/common/png/app-icon/omnirec-icon-512.png";
import { version as packageVersion } from "../../../package.json";
import BrandWordmark from "../../components/BrandWordmark";
import { Button, StatusBadge, cx } from "../../components/ui/Controls";
import UpgradeDialog from "./UpgradeDialog";
import { DropdownMenu } from "../../components/arc/dropdown-menu/dropdown-menu";
import {
  appCheckUpdate,
  appOpenDataDir,
  describeError,
  isTauri,
  logsOpen,
  openUrl,
  type AppInfo,
  type FfmpegStatus,
  type UpdateCheckResult,
} from "../../lib/ipc";
import { useNotify } from "../../lib/notify";

const GITHUB_REPO_URL = "https://github.com/Joftal/OmniRec";
const GITHUB_ISSUES_URL = "https://github.com/Joftal/OmniRec/issues";

// 会话级缓存：切换设置子页时不重复发起远端请求，点击「检查更新」仍强制刷新。
let cachedUpdateResult: UpdateCheckResult | null = null;
let pendingCheck: Promise<UpdateCheckResult> | null = null;

interface AboutSectionProps {
  info: AppInfo | null;
  ffmpeg: FfmpegStatus | null;
  highlighted?: boolean;
}

const CREDITS_LIST = [
  { name: "Tauri", role: "settings.aboutRoleTauri", license: "Apache-2.0 / MIT", url: "https://tauri.app" },
  { name: "Rust", role: "settings.aboutRoleRust", license: "Apache-2.0 / MIT", url: "https://www.rust-lang.org" },
  { name: "React", role: "settings.aboutRoleReact", license: "MIT", url: "https://react.dev" },
  { name: "TypeScript", role: "settings.aboutRoleTs", license: "Apache-2.0", url: "https://www.typescriptlang.org" },
  { name: "Vite", role: "settings.aboutRoleVite", license: "MIT", url: "https://vite.dev" },
  { name: "Tailwind CSS", role: "settings.aboutRoleTailwind", license: "MIT", url: "https://tailwindcss.com" },
  { name: "FFmpeg", role: "settings.aboutRoleFfmpeg", license: "LGPL / GPL", url: "https://ffmpeg.org" },
  { name: "SQLite / rusqlite", role: "settings.aboutRoleSqlite", license: "Public Domain / MIT", url: "https://sqlite.org" },
  { name: "Tokio & Axum", role: "settings.aboutRoleTokio", license: "MIT", url: "https://tokio.rs" },
  { name: "hls.js", role: "settings.aboutRoleHls", license: "Apache-2.0", url: "https://github.com/video-dev/hls.js" },
  { name: "Lucide Icons", role: "settings.aboutRoleLucide", license: "ISC", url: "https://lucide.dev" },
] as const;

function formatPlatformLabel(platform: string | undefined, desktopLabel: string): string {
  if (!platform) return desktopLabel;
  const lower = platform.toLowerCase();
  if (lower.includes("mac") || lower.includes("darwin")) return "macOS";
  if (lower.includes("win")) return "Windows";
  if (lower.includes("linux")) return "Linux";
  return platform;
}

function extractShortFfmpegVersion(raw?: string | null): string | null {
  if (!raw) return null;
  const match = /ffmpeg\s+version\s+([^\s]+)/i.exec(raw);
  return match ? match[1] : raw.slice(0, 24);
}

export function AboutSection({ info, ffmpeg, highlighted }: AboutSectionProps) {
  const { t } = useTranslation();
  const tRef = useRef(t);
  tRef.current = t;
  const notify = useNotify();

  const [updateResult, setUpdateResult] = useState<UpdateCheckResult | null>(cachedUpdateResult);
  const [checking, setChecking] = useState(() => isTauri() && (!cachedUpdateResult || !!pendingCheck));
  const [creditsOpen, setCreditsOpen] = useState(false);
  const [upgradeOpen, setUpgradeOpen] = useState(false);
  const version = info?.version || updateResult?.currentVersion || packageVersion;
  const platformLabel = formatPlatformLabel(info?.platform, t("settings.aboutPlatformDesktop"));
  const archLabel = info?.arch === "aarch64" ? "arm64" : info?.arch;
  const systemLabel = archLabel ? `${platformLabel} ${archLabel}` : platformLabel;

  const runCheckUpdate = useCallback(
    async (manual: boolean) => {
      if (!isTauri()) return;
      setChecking(true);
      try {
        pendingCheck ??= appCheckUpdate().finally(() => { pendingCheck = null; });
        const res = await pendingCheck;
        cachedUpdateResult = res;
        setUpdateResult(res);
        if (manual) {
          const tr = tRef.current;
          if (res.source === "offline") {
            notify.warning(tr("settings.aboutUpdateOffline"));
          } else if (!res.latestVersion) {
            notify.warning(tr("settings.aboutNoRelease"));
          } else if (res.hasUpdate) {
            notify.info(
              tr("settings.aboutUpdateAvailable", {
                version: res.latestVersion,
                current: res.currentVersion,
              }),
            );
          } else {
            notify.success(tr("settings.aboutUpToDate"));
          }
        }
      } catch (err) {
        cachedUpdateResult = null;
        setUpdateResult(null);
        if (manual) {
          notify.error(describeError(err));
        }
      } finally {
        setChecking(false);
      }
    },
    [notify],
  );

  useEffect(() => {
    if (cachedUpdateResult && !pendingCheck) return;
    void runCheckUpdate(false);
  }, [runCheckUpdate]);

  const openExternal = useCallback(
    async (url: string) => {
      try {
        if (isTauri()) {
          await openUrl(url);
        } else {
          window.open(url, "_blank", "noopener,noreferrer");
        }
      } catch (err) {
        notify.error(describeError(err));
      }
    },
    [notify],
  );

  const ffmpegFound = Boolean(ffmpeg?.path && ffmpeg.source !== "missing");
  const ffmpegShortVersion = ffmpegFound ? extractShortFfmpegVersion(ffmpeg?.version) : null;

  const handleCopyEnv = useCallback(async () => {
    const ffText = ffmpegShortVersion
      ? `FFmpeg ${ffmpegShortVersion}`
      : ffmpegFound
        ? t("settings.aboutCopyFfmpegDetected")
        : t("settings.aboutCopyFfmpegMissing");
    const summary = `OmniRec v${version} | ${systemLabel} | ${ffText}`;
    try {
      await navigator.clipboard.writeText(summary);
      notify.success(t("settings.aboutCopiedEnv"));
    } catch {
      notify.info(summary);
    }
  }, [ffmpegFound, ffmpegShortVersion, notify, systemLabel, t, version]);

  const openFolder = async (open: () => Promise<void>) => {
    if (!isTauri()) return;
    try {
      await open();
    } catch (err) {
      notify.error(describeError(err));
    }
  };

  return (
    <div id="set-about" className={cx("space-y-4", highlighted && "rounded-hero ring-2 ring-accent/40")}>
      {/* 1. Hero Card */}
      <section className="relative overflow-hidden rounded-hero border border-line bg-surface shadow-[var(--shadow-card)]">
        <div
          className="pointer-events-none absolute inset-0"
          style={{
            background:
              "radial-gradient(280px 200px at 92% 0%, color-mix(in oklab, var(--c-accent) 14%, transparent), transparent 70%), radial-gradient(240px 180px at 26% 100%, color-mix(in oklab, var(--c-rec) 10%, transparent), transparent 72%)",
          }}
        />
        <div className="relative z-10 flex items-start justify-between gap-5 px-6 pb-5 pt-5">
          <div className="min-w-0 flex-1">
            <div className="flex items-start gap-3.5">
              <div className="relative shrink-0">
                <div
                  aria-hidden="true"
                  className="pointer-events-none absolute inset-1 rounded-full bg-accent/20 blur-2xl"
                />
                <img
                  src={brandLogo}
                  alt="OmniRec"
                  width={112}
                  height={112}
                  draggable={false}
                  className="relative h-[88px] w-[88px] select-none object-contain drop-shadow-[var(--shadow-brand-glow)] sm:h-[112px] sm:w-[112px]"
                />
              </div>
              <div className="min-w-0 flex-1">
                <BrandWordmark size="lg" />
                <h2 className="mt-3 text-display font-bold leading-snug tracking-[-0.02em] text-ink">
                  <span className="text-accent">{t("settings.aboutSloganHighlight")}</span>
                  {t("settings.aboutSloganRest")}
                </h2>
                <p className="mt-2 max-w-[420px] text-body leading-relaxed text-muted">
                  {t("settings.aboutHeroDesc")}
                </p>
              </div>
            </div>
          </div>

          {/* Decorative Live Studio Card */}
          <div
            aria-hidden="true"
            className="hidden w-[216px] shrink-0 rounded-panel border border-line bg-surface/95 p-2.5 shadow-[var(--shadow-card)] sm:block"
          >
            <div className="mb-2 flex items-center justify-between text-meta text-faint">
              <span className="font-semibold text-ink-soft">{t("settings.aboutStudioTitle")}</span>
              <StatusBadge size="sm" tone="rec">{t("settings.aboutStudioRec")}</StatusBadge>
            </div>
            <div className="mb-2 grid grid-cols-2 gap-1.5">
              <div className="flex h-11 flex-col justify-between rounded-card border border-accent-line bg-accent-soft p-1.5">
                <span className="text-micro font-bold text-accent-text">{t("settings.aboutStudioBilibili4k")}</span>
                <div className="h-1 w-3/4 rounded-full bg-accent/60" />
              </div>
              <div className="flex h-11 flex-col justify-between rounded-card border border-line bg-raised p-1.5">
                <span className="text-micro font-semibold text-muted">{t("settings.aboutStudioDouyu60fps")}</span>
                <div className="h-1 w-1/2 rounded-full bg-line-strong" />
              </div>
            </div>
            <div className="space-y-1 rounded-card bg-raised px-2 py-1.5 text-micro text-muted">
              <p className="truncate">{t("settings.aboutStudioDanmakuSync")}</p>
              <p className="truncate">{t("settings.aboutStudioMp4RemuxLocal")}</p>
            </div>
          </div>
        </div>

        {/* 6-Item Capability Strip */}
        <div className="relative z-10 grid grid-cols-3 border-t border-line bg-surface sm:grid-cols-6">
          {[
            {
              label: t("settings.aboutFeatMultiPlatform"),
              color: "#3b82f6",
              icon: (
                <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9">
                  <rect x="2" y="4" width="20" height="14" rx="2" />
                  <path d="M8 21h8M12 18v3" />
                </svg>
              ),
            },
            {
              label: t("settings.aboutFeatAutoRecord"),
              color: "#ef4444",
              icon: (
                <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9">
                  <circle cx="12" cy="12" r="9" />
                  <circle cx="12" cy="12" r="3.5" fill="currentColor" />
                </svg>
              ),
            },
            {
              label: t("settings.aboutFeatDanmaku"),
              color: "#8b5cf6",
              icon: (
                <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9">
                  <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z" />
                  <path d="M8 9h8M8 13h5" />
                </svg>
              ),
            },
            {
              label: t("settings.aboutFeatMerge"),
              color: "#f59e0b",
              icon: (
                <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9">
                  <path d="m16 3 4 4-4 4" />
                  <path d="M20 7H4" />
                  <path d="m8 21-4-4 4-4" />
                  <path d="M4 17h16" />
                </svg>
              ),
            },
            {
              label: t("settings.aboutFeatPlayback"),
              color: "#10b981",
              icon: (
                <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9">
                  <polygon points="6 4 20 12 6 20 6 4" />
                </svg>
              ),
            },
            {
              label: t("settings.aboutFeatPrivacy"),
              color: "#06b6d4",
              icon: (
                <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9">
                  <path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z" />
                </svg>
              ),
            },
          ].map((feat, idx) => (
            <div
              key={feat.label}
              className={cx(
                "flex flex-col items-center gap-1.5 px-2 py-3 text-caption font-medium text-ink-soft",
                idx > 0 && "sm:border-l sm:border-line",
              )}
            >
              <span style={{ color: feat.color }}>{feat.icon}</span>
              <span className="truncate">{feat.label}</span>
            </div>
          ))}
        </div>
      </section>

      <section className="@container divide-y divide-line rounded-panel border border-line bg-surface px-5 text-body shadow-[var(--shadow-panel-soft)]">
        <AboutVersionRow
          version={version}
          result={updateResult}
          checking={checking}
          onCheck={() => void runCheckUpdate(true)}
          onDetails={() => setUpgradeOpen(true)}
        />
        <div className={ROW}>
          <span className={LABEL}>{t("settings.aboutRuntime")}</span>
          <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 text-ink-soft">
            <span>{systemLabel}</span>
            <span className={cx("min-w-0 wrap-anywhere border-l border-line-strong pl-3", !ffmpegFound && "text-warn")}>
              {ffmpegFound
                ? t("settings.aboutFfmpegReady", { version: ffmpegShortVersion || t("settings.aboutFfmpegVersionFallback") })
                : t("settings.aboutFfmpegMissing")}
            </span>
          </div>
          <div className={ACTIONS}>
            <Button variant="ghost" title={t("settings.aboutCopyEnv")} onClick={() => void handleCopyEnv()}>
              <Copy size={14} aria-hidden />
              {t("settings.aboutCopyInfo")}
            </Button>
            <DropdownMenu
              size="md"
              align="end"
              side="top"
              className="min-h-8! min-w-[92px]! gap-1.5! px-2!"
              label={t("settings.aboutFolders")}
              items={[
                { label: t("settings.aboutOpenDataDir"), icon: <FolderOpen size={15} />, onSelect: () => void openFolder(appOpenDataDir) },
                { label: t("settings.aboutOpenLogDir"), icon: <FileText size={15} />, onSelect: () => void openFolder(logsOpen) },
              ]}
            />
          </div>
        </div>
      </section>

      <footer className="flex flex-wrap items-center justify-between gap-x-4 gap-y-1 px-1 text-caption text-muted">
        <span className="text-faint">{t("settings.aboutCopyright")}</span>
        <nav className="flex flex-wrap items-center gap-x-3 gap-y-1" aria-label={t("settings.aboutLinks")}>
          <button type="button" className={FOOTER_LINK} onClick={() => void openExternal(GITHUB_REPO_URL)}>
            <svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden>
              <path d="M12 .5C5.65.5.5 5.65.5 12c0 5.08 3.29 9.39 7.86 10.91.57.1.78-.25.78-.55v-1.95c-3.2.7-3.87-1.36-3.87-1.36-.52-1.33-1.28-1.69-1.28-1.69-1.05-.72.08-.7.08-.7 1.16.08 1.77 1.19 1.77 1.19 1.03 1.76 2.7 1.25 3.36.96.1-.75.4-1.25.73-1.54-2.55-.29-5.24-1.28-5.24-5.68 0-1.25.45-2.28 1.18-3.08-.12-.29-.51-1.46.11-3.04 0 0 .97-.31 3.16 1.18a10.9 10.9 0 0 1 5.76 0c2.2-1.49 3.16-1.18 3.16-1.18.63 1.58.23 2.75.11 3.04.74.8 1.18 1.83 1.18 3.08 0 4.41-2.69 5.39-5.25 5.67.41.36.78 1.06.78 2.14v3.17c0 .31.21.66.79.55A11.5 11.5 0 0 0 23.5 12C23.5 5.65 18.35.5 12 .5z" />
            </svg>
            {t("settings.aboutLinkRepo")}
            <ArrowUpRight size={12} className="-ml-1" aria-hidden />
          </button>
          <button type="button" className={FOOTER_LINK} onClick={() => void openExternal(GITHUB_ISSUES_URL)}>
            <MessageSquareText size={14} aria-hidden />
            {t("settings.aboutCardIssuesTitle")}
            <ArrowUpRight size={12} className="-ml-1" aria-hidden />
          </button>
          <button type="button" className={FOOTER_LINK} aria-haspopup="dialog" onClick={() => setCreditsOpen(true)}>
            <Layers size={14} aria-hidden />
            {t("settings.aboutLinkCredits")}
          </button>
        </nav>
      </footer>

      <Dialog open={creditsOpen} onOpenChange={setCreditsOpen}>
        <DialogContent title={t("settings.aboutLinkCredits")} aria-describedby={undefined}>
          <div className="divide-y divide-line">
            {CREDITS_LIST.map((lib) => (
              <button
                key={lib.name}
                type="button"
                className="focus-ring grid w-full grid-cols-[1.1fr_1fr_auto] items-center gap-2 py-2 text-left text-field text-muted hover:text-accent-text"
                onClick={() => void openExternal(lib.url)}
              >
                <span className="font-semibold text-ink">{lib.name}</span>
                <span>{t(lib.role)}</span>
                <span className="flex min-w-32 items-center justify-end gap-1 text-caption">
                  {lib.license}
                  <ArrowUpRight size={12} aria-hidden />
                </span>
              </button>
            ))}
          </div>
        </DialogContent>
      </Dialog>
      <UpgradeDialog
        open={upgradeOpen}
        onOpenChange={setUpgradeOpen}
        currentVersion={version}
        isMac={info?.platform ? platformLabel === "macOS" : /Mac/i.test(navigator.platform || navigator.userAgent)}
        updateResult={updateResult}
        checking={checking}
        onRecheck={() => runCheckUpdate(true)}
        onOpenExternal={openExternal}
      />
    </div>
  );
}

const ROW = "grid min-h-[62px] grid-cols-[auto_1fr] items-center gap-x-3 gap-y-2 py-3 @[540px]:grid-cols-[minmax(64px,auto)_1fr_auto]";
const LABEL = "font-medium text-muted";
const ACTIONS = "col-span-2 flex items-center justify-end gap-1 @[540px]:col-span-1";
const FOOTER_LINK = "focus-ring inline-flex min-h-8 items-center gap-1.5 rounded-ctl px-1 text-field hover:bg-accent-soft hover:text-accent-text";

interface VersionRowProps {
  version: string;
  result: UpdateCheckResult | null;
  checking: boolean;
  onCheck: () => void;
  onDetails: () => void;
}

export function AboutVersionRow({ version, result, checking, onCheck, onDetails }: VersionRowProps) {
  const { t } = useTranslation();
  const offline = !result || result.source === "offline";
  const available = !checking && !offline && result.hasUpdate && result.latestVersion;

  function getStatus() {
    if (checking) return { text: t("settings.aboutCheckingUpdate"), color: "text-muted" };
    if (offline) return { text: t("settings.aboutOffline"), color: "text-warn" };
    if (available) return { text: t("settings.aboutNewVersion", { version: available }), color: "text-accent-text" };
    if (result?.latestVersion) return { text: t("settings.aboutUpToDate"), color: "text-ok" };
    return { text: t("settings.upgradeBadgeNoRelease"), color: "text-muted" };
  }
  const status = getStatus();

  return (
    <div className={ROW}>
      <span className={LABEL}>{t("settings.aboutCurrentVersion")}</span>
      <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-1 wrap-anywhere">
        <strong className="font-mono text-heading tracking-tight text-ink">v{version}</strong>
        <span role="status" className={cx("text-caption font-medium", status.color)}>
          {status.text}
        </span>
      </div>
      <div className={ACTIONS}>
        {!available && (
          <Button variant="ghost" disabled={checking} onClick={onDetails}>
            {t("settings.aboutChangelogLink")}
          </Button>
        )}
        <Button
          variant="primary"
          className="min-w-[92px]"
          loading={checking}
          loadingLabel={t("settings.aboutCheckingBtn")}
          onClick={available ? onDetails : onCheck}
        >
          {available ? t("settings.aboutOpenUpgrade") : t(offline ? "settings.aboutRetryCheck" : "settings.aboutCheckUpdate")}
        </Button>
      </div>
    </div>
  );
}
