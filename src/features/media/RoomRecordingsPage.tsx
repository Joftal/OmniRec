import { applyThumbnails } from "./thumbnailBatch";
import { formatPlaybackError } from "../watch/playbackErrorText";
import { sanitizeDisplayText } from "../../lib/describeError";
import { autoMergeSpaceText } from "../tasks/autoMergePlan";
import {
  formatTaskActionError,
  formatTaskFailureDisplay,
  localizeTaskMessage,
} from "../tasks/taskEventText";
import {
  clipSpecInput,
  groupSpecInput,
  mergeFailureNotice,
  mergeNotice,
  mergeOutputSpecInput,
  mergePreviewEntries,
  postResultSpecInput,
} from "./mergeNotice";
import { resolveRetainNotice, type OverlapRetainNotice } from "./overlapNotice";
import { mediaSpecLabel } from "../recording/mediaSpec";
import { RecordingReportNotice } from "../recording/RecordingReportNotice";
import { useRecordingReports } from "../recording/useRecordingReports";
import { layerHandlesKey } from "../../lib/keyboard";
import { activateFocusTrap } from "../../lib/focusTrap";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { FileQuestion, MessageSquareText, MonitorX } from "lucide-react";
import { createWorkspaceFullscreen } from "../watch/workspaceFullscreen";
import ReplayDanmakuList, { type ReplayChatHandle } from "./ReplayDanmakuList";
import {
  currentReplayWindow, hasOriginalVideo, manualReplayVariant, mergeBlockReason, missingRecordingState, replayActionKey,
  replayClipTotal, replayStopReason, replayTarget, sourceStatusKey, type ReplayWindow,
} from "./replayChat";
import Player, { type PlayerStats, type ReplayControls } from "../watch/Player";
import DanmakuCanvas from "../watch/DanmakuCanvas";
import WindowControls from "../../components/WindowControls";
import { Button, Segmented, Switch, cx } from "../../components/ui/Controls";
import { MEDIA_CORNER_BADGE, MEDIA_CORNER_BADGE_BUTTON } from "../../components/ui/mediaBadge";
import { SelectMenu } from "../../components/ui/SelectMenu";
import PageEmpty from "../../components/ui/PageEmpty";
import EmptyArt from "../../components/ui/EmptyArt";
import { useNotify } from "../../lib/notify";
import { useDanmakuPrefs } from "../../lib/danmakuPrefs";
import PlatformPreview from "../../components/ui/PlatformPreview";
import { burnOptionsFromSettings } from "../../lib/burnOptions";
import BurnDialog, { burnBlockKey } from "./BurnDialog";
import ChatArchive from "./ChatArchive";
import InlineAlert from "../../components/ui/InlineAlert";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { FilterChip, PageBody, PageHeader, PageSearch, PageShell, PageToolbar } from "../../components/ui/PageShell";
import {
  isTauri,
  mediaChatProtected,
  mediaClipSummary,
  mediaDeleteGroup,
  mediaDeleteSource,
  mediaDanmaku,
  mediaFiles,
  mediaGroupClips,
  mediaList,
  mediaOverlap,
  mediaPlay,
  mediaReveal,
  mediaRevealFile,
  mediaRevealSource,
  mediaStop,
  mediaStopVariant,
  mergePreview,
  onMediaChanged,
  settingsGet,
  onMediaThumb,
  onPostProgress,
  postCancel,
  postRetry,
  sessionBurnDanmaku,
  sessionBurnPreflight,
  sessionBurnRetry,
  sessionExportDanmaku,
  sessionRemux,
  sessionsMerge,
  type MediaFile,
  type MediaItem,
  type Playback,
  type PlaybackVariant,
  type BurnOptions,
  type PostProgress,
  type PostResult,
  type RoomRecord,
  type Settings,
} from "../../lib/ipc";
import {
  formatOverlapSeconds,
  resolveSafeOverlapMs,
  type ClipFinishedInfo,
  type ClipWatchUpdate,
} from "./clipContinuity";
import {
  SameGroupAutoNextGate,
  autoNextClipVersion,
  clipWithPlaybackDuration,
  isAutoNextClipReady,
  pickAutoNextVariant,
  requestSameGroupAutoNext,
  sortAutoNextClips,
  type AutoNextCurrent,
  type AutoNextNotice,
  type AutoNextSwitchContext,
} from "./sameGroupAutoNext";
import {
  replayPlaybackInfoRows,
  replayPlaybackSourceKey,
  replayPlaybackSourceMatches,
  type ReplayPlaybackInfoRowKey,
} from "./replayPlaybackInfo";

const PAGE_SIZE = 60;
const REPLAY_CHAT_KEY = "omnirec.replayChat";
const VOLUME_KEY = "omnirec.mediaVolume";
// 回放弹幕按播放位置附近取窗口：长录像的整轨可达几十 MB，不能一次塞进 webview。
const DANMAKU_WINDOW_MS = 120_000;
const DANMAKU_MARGIN_MS = 30_000;

let playbackSessionSeq = 0;

/** 每次新片段/新版本/重新打开都换会话标识，供播放器事件与页面状态对账。 */
function nextPlaybackSessionId(): string {
  playbackSessionSeq += 1;
  return "clip-playback-" + playbackSessionSeq;
}

const FILE_ROLE: Record<string, string> = {
  main: "media.mainFile",
  source: "media.sourceFile",
  burn: "media.burnFile",
  derived: "media.derivedFile",
};

const VARIANT_LABEL: Record<PlaybackVariant, string> = {
  main: "media.mainFile",
  source: "media.sourceFile",
  burn: "media.burnVariant",
};

const PLAYBACK_INFO_LABEL: Record<ReplayPlaybackInfoRowKey, string> = {
  resolution: "watch.playback.resolution",
  bitrate: "watch.playback.bitrate",
  dropped: "watch.playback.dropped",
};

type SortKey = "recent" | "duration" | "size";
type Range = 0 | 1 | 7 | 30;

/** 媒体库卡片：一场直播下挂多个片段。 */
type MediaGroup = {
  id: string;
  clips: MediaItem[];
  primary: MediaItem;
  size: number;
  durationMs: number;
  danmakuCount: number;
  clipCount: number;
  specsMixed?: boolean;
};

type RemovalRequest =
  | { kind: "source"; item: MediaItem; playbackId: string }
  | { kind: "permanent"; item: MediaItem; playbackId: string; ids: string[] }
  | { kind: "forget"; item: MediaItem; ids: string[] };

const removalCopy = {
  source: ["media.deleteSourceTitle", "media.deleteSourceBody", "media.confirmDeleteSource"],
  permanent: ["media.deleteAllTitle", "media.deleteAllBody", "media.confirmDeleteAll"],
  forget: ["media.forgetTitle", "media.forgetBody", "media.forget"],
} as const;

function baseName(path: string): string {
  const index = Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"));
  return index >= 0 ? path.slice(index + 1) : path;
}

function formatSize(bytes: number): string {
  if (bytes <= 0) return "—";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return value.toFixed(unit === 0 ? 0 : 1) + " " + units[unit];
}

function formatDuration(ms: number): string {
  if (ms <= 0) return "—";
  const total = Math.round(ms / 1000);
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  return hours > 0 ? hours + ":" + pad(minutes) + ":" + pad(seconds) : minutes + ":" + pad(seconds);
}

function formatDate(ts: number): string {
  const date = new Date(ts * 1000);
  const pad = (n: number) => String(n).padStart(2, "0");
  return (
    date.getFullYear() +
    "-" +
    pad(date.getMonth() + 1) +
    "-" +
    pad(date.getDate()) +
    " " +
    pad(date.getHours()) +
    ":" +
    pad(date.getMinutes()) +
    ":" +
    pad(date.getSeconds())
  );
}



function loadVolume(): number {
  try {
    const raw = window.localStorage.getItem(VOLUME_KEY);
    const value = raw === null ? 0 : Number(raw);
    return Number.isFinite(value) ? Math.min(1, Math.max(0, value)) : 0;
  } catch {
    return 0;
  }
}

// 头像缺图时的占位底色：只用于字母圆底，不做平台色点。
const PLATFORM_TINT: Record<string, string> = {
  bilibili: "#1f6f9e",
  douyu: "#9a4a12",
  huya: "#8a6414",
  soop: "#007ac5",
  douyin: "#8d1f42",
};

// 录像网格：卡片最小 228。
const GRID_STYLE = { gridTemplateColumns: "repeat(auto-fill, minmax(228px, 1fr))" };

function IconPlay() {
  return (
    <svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor" aria-hidden>
      <path d="M5.2 3.4c0-.5.55-.8.97-.53l6.1 4.1c.4.26.4.84 0 1.1l-6.1 4.1a.62.62 0 0 1-.97-.53V3.4Z" />
    </svg>
  );
}

function IconClose() {
  return (
    <svg width="13" height="13" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <path d="m3.4 3.4 7.2 7.2M10.6 3.4l-7.2 7.2" strokeLinecap="round" />
    </svg>
  );
}

function IconBack() {
  return (
    <svg width="12" height="12" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <path d="M8.4 3 4.4 7l4 4" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

function IconChevron({ direction }: { direction: "left" | "right" }) {
  return (
    <svg
      width="12"
      height="12"
      viewBox="0 0 14 14"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.4"
      aria-hidden
      className={direction === "right" ? "rotate-180" : undefined}
    >
      <path d="M8.4 3 4.4 7l4 4" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

function IconChevronDown() {
  return (
    <svg width="12" height="12" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
      <path d="m3 5.2 4 4 4-4" strokeLinecap="round" strokeLinejoin="round" />
    </svg>
  );
}

function IconInfo() {
  return (
    <svg width="12" height="12" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.3" aria-hidden>
      <circle cx="7" cy="7" r="5.1" />
      <path d="M7 6.5v3" strokeLinecap="round" />
      <circle cx="7" cy="4.6" r=".7" fill="currentColor" stroke="none" />
    </svg>
  );
}

function IconFolder() {
  return (
    <svg width="13" height="13" viewBox="0 0 14 14" fill="none" stroke="currentColor" strokeWidth="1.3" aria-hidden>
      <path
        d="M1.9 3.5c0-.4.3-.7.7-.7h2.4l1.1 1.2h5.3c.4 0 .7.3.7.7v6.1c0 .4-.3.7-.7.7H2.6a.7.7 0 0 1-.7-.7V3.5Z"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** 剧院详情面板的一行：左标签右值，值可等宽显示数字或自动换行。 */
function DetailRow({
  label,
  value,
  mono,
  wrap,
  title,
}: {
  label: string;
  value: ReactNode;
  mono?: boolean;
  wrap?: boolean;
  title?: string;
}) {
  return (
    <div className="flex items-baseline justify-between gap-3">
      <dt className="shrink-0 text-caption text-white/40">{label}</dt>
      <dd
        title={title}
        className={cx(
          "min-w-0 text-right text-caption text-white/85",
          wrap ? "break-words" : "truncate",
          mono && "font-mono tabular-nums",
        )}
      >
        {value}
      </dd>
    </div>
  );
}

/** 深色面板里的次要操作按钮，和浅色主题的 Button 分开，避免主题色打架。 */
function DetailAction({
  children,
  onClick,
  disabled,
  tone = "default",
}: {
  children: ReactNode;
  onClick: () => void;
  disabled?: boolean;
  tone?: "default" | "danger";
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled}
      className={cx(
        "focus-ring flex h-8 items-center justify-center rounded-ctl border px-2 text-caption transition-colors disabled:cursor-not-allowed disabled:opacity-40",
        tone === "danger"
          ? "border-rec/25 text-rec hover:bg-rec/10"
          : "border-white/10 bg-white/[0.04] text-white/75 hover:bg-white/10 hover:text-white",
      )}
    >
      {children}
    </button>
  );
}

type ClipSummaryInfo = Awaited<ReturnType<typeof mediaClipSummary>>;
type ClipSummaryState =
  | { state: "loading" }
  | { state: "ready"; summary: ClipSummaryInfo }
  | { state: "failed" };
type MergePreviewInfo = Awaited<ReturnType<typeof mergePreview>>;
/** 合并确认框状态：只有需要转码时才会创建；failed 时保留同一框方便重试。 */
type MergeConfirmState = {
  groupId: string;
  sessionIds: string[];
  preview: MergePreviewInfo;
  clips?: MediaItem[];
  failed: boolean;
};

/** 手动切到下一段且未跳过重合时的说明；原因只由后端结构化复核结果决定。 */
type RetainNotice = OverlapRetainNotice;

/** 整场时长/去重估计保留到百分之一秒，与单段时长的整秒显示区分开。 */
function formatDurationFine(ms: number): string {
  const total = Math.max(0, Math.round(ms / 10));
  const centis = total % 100;
  const totalSeconds = Math.floor(total / 100);
  const hours = Math.floor(totalSeconds / 3600);
  const minutes = Math.floor((totalSeconds % 3600) / 60);
  const seconds = totalSeconds % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  const tail = (hours > 0 ? pad(minutes) : String(minutes)) + ":" + pad(seconds) + "." + pad(centis);
  return hours > 0 ? hours + ":" + tail : tail;
}

/** 重合秒数最多保留两位小数，去掉多余的 0。 */
function formatSeconds(ms: number): string {
  return String(Number((Math.max(0, ms) / 1000).toFixed(2)));
}

/** 整场时长检测结果：只在展开整组或打开回放后出现；未显示整组片段时不给估计值。 */
function DedupHint({
  group,
  state,
  missingClips,
}: {
  group: MediaGroup;
  state: ClipSummaryState;
  missingClips: number;
}) {
  const { t } = useTranslation();
  if (state.state === "loading") {
    return <p className="text-meta leading-4 text-faint">{t("media.dedupChecking")}</p>;
  }
  if (state.state === "failed") {
    return <p className="text-meta leading-4 text-faint">{t("media.dedupFailed")}</p>;
  }
  const summary = state.summary;
  if (!summary.complete) {
    return <p className="text-meta leading-4 text-faint">{t("media.dedupIncomplete")}</p>;
  }
  if (missingClips > 0) {
    return <p className="text-meta leading-4 text-faint">{t("media.dedupNotWhole")}</p>;
  }
  if (summary.overlapMs <= 0) {
    return <p className="text-meta leading-4 text-faint">{t(summary.insufficient > 0 ? "media.dedupNone" : "media.dedupClean")}</p>;
  }
  return (
    <div className="text-meta leading-4">
      <div className="font-medium text-accent-text">
        {t("media.dedupEstimate", {
          duration: formatDurationFine(Math.max(0, group.durationMs - summary.overlapMs)),
        })}
      </div>
      <div className="text-muted">
        {summary.insufficient > 0 && <p>{t("media.dedupPartial", { n: summary.insufficient })}</p>}
        {t("media.dedupDetail", { n: summary.confirmed, seconds: formatSeconds(summary.overlapMs) })}
      </div>
    </div>
  );
}

/** 浅色弹窗里的规格行，与深色剧院的 DetailRow 区分主题色。 */
function SpecRow({ label, value, mono }: { label: string; value: ReactNode; mono?: boolean }) {
  return (
    <div className="flex items-baseline justify-between gap-3">
      <dt className="shrink-0 text-faint">{label}</dt>
      <dd className={cx("min-w-0 break-words text-right text-ink", mono && "font-mono tabular-nums")}>{value}</dd>
    </div>
  );
}

/** 277 合并预检确认框：仅在无法无损拼接（transcode）时弹出，取消不启动转码。 */
function MergeTranscodeDialog({
  pending,
  submitting,
  onCancel,
  onConfirm,
}: {
  pending: MergeConfirmState | null;
  submitting: boolean;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const { t } = useTranslation();
  const preview = pending?.preview;
  const outputSpec = preview ? mediaSpecLabel(mergeOutputSpecInput(preview)) : "";
  const previewNotices = preview
    ? mergePreviewEntries(preview, (key, params) => (params ? t(key, params) : t(key)))
    : [];
  const spaceText = preview
    ? autoMergeSpaceText(
        preview,
        (key, params) => (params ? t(key, params) : t(key)),
        !submitting && !pending.failed,
      )
    : "";
  const archiveText = preview
    ? preview.archiveBytes > 0
      ? t("media.mergeSpecArchiveValue", { size: formatSize(preview.archiveBytes) })
      : preview.legacyClips > 0
        ? t("media.mergeSpecArchiveLegacyOnly")
        : t("media.mergeSpecArchiveNone")
    : "";
  return (
    <Dialog
      open={pending !== null}
      onOpenChange={(open) => {
        if (!open) onCancel();
      }}
    >
      <DialogContent
        title={t("media.mergeTranscodeTitle")}
        description={t("media.mergeTranscodeDesc")}
        size="md"
      >
        {pending && preview ? (
          <div className="space-y-3">
            <dl className="space-y-1.5 rounded-card border border-line bg-raised/50 px-3 py-2.5 text-caption">
              <SpecRow label={t("media.mergeSpecOutput")} value={t("media.mergeSpecOutputValue")} />
              <SpecRow
                label={t("media.mergeSpecResolution")}
                value={outputSpec}
              />
              <SpecRow label={t("media.mergeSpecFps")} value={t("media.mergeSpecFpsValue")} />
              <SpecRow label={t("media.mergeSpecDuration")} value={formatDurationFine(preview.durationMs)} mono />
              {preview.removedMs > 0 ? (
                <SpecRow
                  label={t("media.mergeSpecRemoved")}
                  value={t("media.mergeSpecRemovedValue", { seconds: formatSeconds(preview.removedMs) })}
                  mono
                />
              ) : null}
              <SpecRow label={t("media.mergeSpecSpace")} value={spaceText} />
              <SpecRow label={t("media.mergeSpecArchive")} value={archiveText} />
            </dl>
            {pending.clips && pending.clips.length > 0 ? (
              <div className="rounded-card border border-line bg-raised/35 px-3 py-2 text-meta leading-4">
                <p className="mb-1.5 font-medium text-muted">{t("media.mergeInputClips")}</p>
                <ul className="max-h-28 space-y-1 overflow-y-auto">
                  {pending.clips.map((clip) => {
                    const spec = mediaSpecLabel(clipSpecInput(clip));
                    return (
                      <li
                        key={clip.id}
                        className="flex flex-wrap items-baseline justify-between gap-x-2 gap-y-0.5 text-ink-soft"
                      >
                        <span className="shrink-0 font-mono tabular-nums text-faint">
                          {t("media.clipIndex", { n: clip.clipIndex + 1 })}
                        </span>
                        <span className="min-w-0 break-words text-right">{spec}</span>
                      </li>
                    );
                  })}
                </ul>
              </div>
            ) : null}
            {preview.legacyClips > 0 ? (
              <p className="break-words text-meta leading-4 text-muted">
                {t("media.mergeLegacyClips", { n: preview.legacyClips })}
              </p>
            ) : null}
            <p className="text-meta leading-4 text-faint">{t("media.mergeSpecNote")}</p>
            {previewNotices.length > 0 ? (
              <div role="status" className="space-y-0.5 text-meta leading-4">
                {previewNotices.map((entry, index) => (
                  <p
                    key={index}
                    className={cx(
                      "break-words",
                      entry.kind === "removed" ? "text-muted" : "text-warn",
                    )}
                  >
                    {entry.text}
                  </p>
                ))}
              </div>
            ) : null}
            {pending.failed ? (
              <InlineAlert tone="error">
                {t("media.mergeFailed")} · {t("media.mergeUnchanged")}
              </InlineAlert>
            ) : null}
            <InlineAlert tone="info">{t("media.mergeKeepOriginals")}</InlineAlert>
            <div className="flex justify-end gap-2 pt-1">
              <Button variant="ghost" onClick={onCancel}>
                {t(submitting ? "media.mergeBackground" : "media.cancel")}
              </Button>
              <Button
                variant="primary"
                loading={submitting}
                loadingLabel={t("media.merging")}
                disabled={submitting}
                onClick={onConfirm}
              >
                {pending.failed ? t("media.mergeRetry") : t("media.mergeTranscodeConfirm")}
              </Button>
            </div>
          </div>
        ) : null}
      </DialogContent>
    </Dialog>
  );
}

/** 单个直播间的录制文件：从场次列表进入，不再有全局主播墙。 */
export default function RoomRecordingsPage({
  room,
  onClose,
  autoPlaySameGroup = false,
  onAutoPlaySameGroupChange,
}: {
  room: RoomRecord;
  onClose: () => void;
  autoPlaySameGroup?: boolean;
  onAutoPlaySameGroupChange?: (next: boolean) => void | Promise<void>;
}) {
  const { t, i18n } = useTranslation();
  // 回放页的临时覆盖只属于本页；离开就恢复全局默认。
  useEffect(() => () => useDanmakuPrefs.getState().resetOverride(), []);
  useEffect(() => {
    if (!isTauri()) return;
    void settingsGet()
      .then(setBurnSettings)
      .catch(() => setBurnSettings(null));
  }, []);
  const hostId = room.id;

  // —— 这个房间的录像 ——
  const [items, setItems] = useState<MediaItem[]>([]);
  const [theaterGroup, setTheaterGroup] = useState<{ id: string; clips: MediaItem[] } | null>(null);
  const theaterGroupRef = useRef<{ id: string; clips: MediaItem[] } | null>(null);
  theaterGroupRef.current = theaterGroup;
  const [libraryRevision, setLibraryRevision] = useState(0);
  const [total, setTotal] = useState(0);
  // 已从服务端消费的片段数。点「+N」补组会往 items 里塞额外片段，
  // 不能用 items.length 当分页 offset，否则会跳过或重复后面的片段。
  const [loadedRows, setLoadedRows] = useState(0);
  const loadedRowsRef = useRef(0);
  loadedRowsRef.current = loadedRows;
  // 记录通过「+N」手动展开的分组，后台静默刷新时一并补回，避免展开状态被冲掉。
  const expandedGroupIdsRef = useRef(new Set<string>());
  // 首帧就是加载态：若从 false 起步，effect 生效前会先闪一帧「暂无录像」。
  const [loading, setLoading] = useState(true);
  // 首次载入完成后不再用骨架屏替换已有内容；筛选/刷新时保留当前网格，避免闪烁。
  const [hasLoaded, setHasLoaded] = useState(false);
  const hasLoadedRef = useRef(false);
  const [showSkeleton, setShowSkeleton] = useState(false);
  const [loadingMore, setLoadingMore] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [groupLoading, setGroupLoading] = useState<string | null>(null);

  // —— 共用状态 ——
  const notify = useNotify();
  const [query, setQuery] = useState("");
  const [keyword, setKeyword] = useState("");
  const [range, setRange] = useState<Range>(0);
  const supportsChat = room.platform !== "soop";
  const [chatFilter, setOnlyDanmaku] = useState(false);
  const onlyDanmaku = supportsChat && chatFilter;
  const [sort, setSort] = useState<SortKey>("recent");

  const [busy, setBusy] = useState<string | null>(null);
  const [burnPreflighting, setBurnPreflighting] = useState(false);
  const burnPreflightRef = useRef(false);
  // 后处理进度按 sessionId 存：自动收尾、手动转封装、重试互不覆盖。
  const [postJobs, setPostJobs] = useState<Record<string, PostProgress>>({});
  const [removal, setRemoval] = useState<RemovalRequest | null>(null);
  // 退出动画期间旧按钮可能仍在 DOM 中。同一份确认只能被消费一次。
  const removalRef = useRef<RemovalRequest | null>(null);
  const changeRemoval = useCallback((request: RemovalRequest | null) => {
    removalRef.current = request;
    setRemoval(request);
  }, []);
  // 当前抽屉这条录像登记在册的全部文件；转封装/删源后重新拉。
  const [detailFiles, setDetailFiles] = useState<MediaFile[]>([]);

  const [playing, setPlaying] = useState<{
    item: MediaItem;
    playback: Playback;
    variant: PlaybackVariant;
    startPaused?: boolean;
    /** 本次回放的稳定标识；同片跨窗 seek 时沿用。 */
    playbackId: string;
    /** 成功跳过重合后的提示；切段/切版本/回到开头时清除。 */
    skipNotice: { skippedMs: number } | null;
    /** 手动切下一段未能跳过重合时的说明；切段/切版本/回到开头时清除。 */
    retainNotice: RetainNotice | null;
  } | null>(null);
  const [burnDialogOpen, setBurnDialogOpen] = useState(false);
  const [burnItem, setBurnItem] = useState<MediaItem | null>(null);
  const [burnSettings, setBurnSettings] = useState<Settings | null>(null);
  useEffect(() => {
    if (!playing) {
      setBurnDialogOpen(false);
      setBurnItem(null);
    }
  }, [playing]);
  const [playBusy, setPlayBusy] = useState<string | null>(null);
  const [playbackSuspended, setPlaybackSuspended] = useState(false);
  const [autoNextNotice, setAutoNextNotice] = useState<AutoNextNotice | null>(null);
  const [autoPlaySaving, setAutoPlaySaving] = useState(false);
  const autoPlayRef = useRef(autoPlaySameGroup);
  autoPlayRef.current = autoPlaySameGroup;
  const autoNextGateRef = useRef<SameGroupAutoNextGate | null>(null);
  if (!autoNextGateRef.current) autoNextGateRef.current = new SameGroupAutoNextGate();
  const autoNextRequestRef = useRef<() => void>(() => undefined);
  const theaterWriteRef = useRef(false);
  const playRequestsRef = useRef(new Set<Promise<Playback>>());
  // 查看详情临时借用同一侧栏，退出详情恢复上次的回放列表偏好。
  const [chatEnabled, setChatEnabled] = useState(() => {
    try { return window.localStorage.getItem(REPLAY_CHAT_KEY) === "1"; }
    catch { return false; }
  });
  const [overlayWithChat, setOverlayWithChat] = useState(false);
  const chatHandle = useRef<ReplayChatHandle>(null);
  const chatTrigger = useRef<HTMLButtonElement>(null);
  const replayControls = useRef<ReplayControls>(null);
  const workspace = useRef<ReturnType<typeof createWorkspaceFullscreen> | null>(null);
  const [fullscreen, setFullscreen] = useState(false);
  const fullscreenRef = useRef(false);
  const [infoOpen, setInfoOpen] = useState(false);
  // 概览里的「播放信息」默认收起；展开后才按需订阅播放器每秒统计。
  const [playbackInfoOpen, setPlaybackInfoOpen] = useState(false);
  const [playbackStats, setPlaybackStats] = useState<{
    sourceKey: string;
    stats: PlayerStats;
  } | null>(null);
  const [volume, setVolume] = useState(loadVolume);
  const [playbackRate, setPlaybackRate] = useState(1);
  // 录像弹幕轨：从 JSONL 读进内存，由播放位置驱动，不订阅直播流。
  const trackSource = supportsChat && playing?.item.danmakuPath
    ? JSON.stringify([playing.playbackId, playing.item.id, playing.item.danmakuPath]) : null;
  const [loadedWindow, setLoadedWindow] = useState<ReplayWindow | null>(null);
  const danmakuSeqRef = useRef(0);
  const danmakuLoadingRef = useRef(false);
  const [danmakuLoading, setDanmakuLoading] = useState(false);
  const [danmakuOn, setDanmakuOn] = useState(true);
  const chatOpen = supportsChat && chatEnabled && !infoOpen;
  const showOverlay = chatOpen ? overlayWithChat : danmakuOn;
  const setChat = (open: boolean) => {
    setInfoOpen(false);
    setChatEnabled(open);
    try { window.localStorage.setItem(REPLAY_CHAT_KEY, open ? "1" : "0"); }
    catch { /* 隐私浏览环境下仅本次记忆。 */ }
  };
  const [playPosition, setPlayPosition] = useState(0);
  const danmakuWindow = currentReplayWindow(loadedWindow, trackSource, playPosition);
  const danmakuTrack = danmakuWindow?.messages ?? null;
  /** 播放器 onPlay/onPause 回传，回放暂停时冻结 Canvas 动画。 */
  const [videoPlaying, setVideoPlaying] = useState(false);
  const videoPlayingRef = useRef(false);
  videoPlayingRef.current = videoPlaying;
  const [seekRevision, setSeekRevision] = useState(0);
  // 用户操作时恢复列表跟随。迟到的 seeked 只重建画面弹幕，不能打断已开始的历史翻阅。
  const [chatRevision, setChatRevision] = useState(0);
  const playPositionRef = useRef(0);
  playPositionRef.current = playPosition;

  // 缩略图事件可能比列表先到，先记在 ref 里，下次合并进 items。
  const thumbsRef = useRef(new Map<string, string>());
  // 筛选/排序连续变化时只认最后一次请求，避免慢响应覆盖新结果。
  const loadSeq = useRef(0);
  const playingRef = useRef(playing);
  playingRef.current = playing;
  const playingSource = playing
    ? { playbackId: playing.playbackId, url: playing.playback.url }
    : null;
  const playingSourceKey = replayPlaybackSourceKey(playingSource);
  const theaterRef = useRef<HTMLDivElement | null>(null);
  // 剧院是自定义覆盖层，不是 Radix Dialog；记录打开前的触发按钮，关闭后还焦点。
  const playTriggerRef = useRef<HTMLElement | null>(null);
  const hadPlayingRef = useRef(false);
  const playingItemId = playing?.item.id;
  const playingVariant = playing?.variant;
  const playingGroupId = playing ? playing.item.groupId || playing.item.id : undefined;
  // 离开页面或请求被后一次点击取代时，迟到的 mediaPlay 结果必须自己停掉，
  // 否则后端回放槽位会一直被占着（文档 196-12）。
  const mountedRef = useRef(true);
  const playSeqRef = useRef(0);
  const desiredPlayRef = useRef<{ id: string; variant: PlaybackVariant; seq: number } | null>(null);
  const finishedWatchRef = useRef<
    (ClipFinishedInfo & { itemId: string; variant: PlaybackVariant }) | null
  >(null);

  const invalidateAutoNext = useCallback(() => {
    autoNextGateRef.current?.invalidate();
    setAutoNextNotice((prev) => (prev ? null : prev));
  }, []);

  // A 播放时连续请求 B、C，C 失败只能恢复实际在播的 A，不能恢复已作废的 B。
  const retainCurrentPlayback = useCallback((seq: number) => {
    if (seq !== playSeqRef.current) return;
    const current = playingRef.current;
    desiredPlayRef.current = current ? { id: current.item.id, variant: current.variant, seq } : null;
    setPlayBusy(null);
  }, []);

  const followReplayChat = useCallback(() => {
    setChatRevision((value) => value + 1);
    // 拖动当前视频或按方向键也表示用户已放弃正在加载的跨段跳转。
    const desired = desiredPlayRef.current;
    const current = playingRef.current;
    if (current && desired && (desired.id !== current.item.id || desired.variant !== current.variant)) {
      invalidateAutoNext();
      retainCurrentPlayback(++playSeqRef.current);
    }
  }, [invalidateAutoNext, retainCurrentPlayback]);

  // 只接受当前播放会话的连续观看事件；旧媒体/旧片段迟到的事件按 playbackId 丢弃。
  const handleWatchRange = useCallback((update: ClipWatchUpdate) => {
    const current = playingRef.current;
    if (!current || update.playbackId !== current.playbackId) return;
    const finished = finishedWatchRef.current;
    if (finished && finished.playbackId === update.playbackId && (!update.range || !update.range.completed)) {
      finishedWatchRef.current = null;
      invalidateAutoNext();
    }
  }, [invalidateAutoNext]);

  const handleClipFinished = useCallback((info: ClipFinishedInfo) => {
    const current = playingRef.current;
    if (!current || info.playbackId !== current.playbackId) return;
    // 指定片段正在打开时，旧画面到达片尾不能覆盖用户的跳转。
    if (desiredPlayRef.current && desiredPlayRef.current.id !== current.item.id) return;
    if (!info.completed || info.tailStartMs === null || info.tailEndMs === null) {
      if (finishedWatchRef.current?.playbackId === info.playbackId) finishedWatchRef.current = null;
      invalidateAutoNext();
      return;
    }
    // 同一次连续看完只受理一次完成事件；回拖/重播/错误会先清掉完成态，重新看完才再触发。
    if (
      finishedWatchRef.current?.playbackId === info.playbackId &&
      finishedWatchRef.current.completed
    ) {
      return;
    }
    finishedWatchRef.current = {
      ...info,
      itemId: current.item.id,
      variant: current.variant,
    };
    setAutoNextNotice(null);
    autoNextRequestRef.current();
  }, [invalidateAutoNext]);

  const handlePlayPositionChange = useCallback((positionMs: number) => {
    const current = playingRef.current;
    if (!current || !replayPlaybackSourceMatches({
      playbackId: current.playbackId, url: current.playback.url,
    }, playingSourceKey)) return;
    setPlayPosition(positionMs);
    // 拖回 0 秒即视为从头重看，收起跳过提示；保留提示从 0 秒起播，
    // 不能因开头的进度回传被清掉，只在显式跳回开头或切段时收起。
    if (positionMs <= 1) {
      setPlaying((prev) => (prev?.skipNotice ? { ...prev, skipNotice: null } : prev));
    }
  }, [playingSourceKey]);

  // 只接受当前媒体源（片段/版本/滑窗流）的统计；旧 Player 的迟到回调按源标识丢弃。
  const handlePlaybackStats = useCallback((sourceKey: string, next: PlayerStats | null) => {
    if (!mountedRef.current) return;
    const current = playingRef.current;
    const currentSource = current
      ? { playbackId: current.playbackId, url: current.playback.url }
      : null;
    if (!replayPlaybackSourceMatches(currentSource, sourceKey)) return;
    setPlaybackStats(next ? { sourceKey, stats: next } : null);
  }, []);

  // 新播放会话开始时清掉上一次的完成资格与自动切段提示。
  useEffect(() => {
    finishedWatchRef.current = null;
    autoNextGateRef.current?.invalidate();
    setAutoNextNotice(null);
  }, [playing?.playbackId]);

  // 换段、换版本或换流窗口后立即清空旧统计；旧回调晚到也不能污染新源。
  useEffect(() => {
    setPlaybackStats(null);
  }, [playing?.playbackId, playing?.playback.url]);

  // 详情面板关闭时一并收起播放信息；未展开/已收起时不保留或订阅每秒统计。
  useEffect(() => {
    if (!infoOpen) setPlaybackInfoOpen(false);
  }, [infoOpen]);

  useEffect(() => {
    if (infoOpen && playbackInfoOpen) return;
    setPlaybackStats((prev) => (prev === null ? prev : null));
  }, [infoOpen, playbackInfoOpen]);

  // 关闭连播立即废弃在途请求；重新打开不追溯已经播完的段。
  useEffect(() => {
    if (!autoPlaySameGroup) invalidateAutoNext();
  }, [autoPlaySameGroup, invalidateAutoNext]);

  // 整场交界检测结果按组缓存；只在展开整组或打开回放时请求，不在列表自动触发。
  const [clipSummaries, setClipSummaries] = useState<Record<string, ClipSummaryState>>({});
  // 合并预检确认框：仅 transcode 为 true 时出现。
  const [mergeConfirm, setMergeConfirm] = useState<MergeConfirmState | null>(null);
  const [mergeSubmitting, setMergeSubmitting] = useState(false);
  const summarySeqRef = useRef(new Map<string, number>());
  const mergeSeqRef = useRef(0);

  // 请求整场交界摘要：同一组只认最后一次请求，旧响应或卸载后的响应不得回写。
  const requestClipSummary = useCallback((groupId: string) => {
    if (!isTauri()) return;
    const seq = (summarySeqRef.current.get(groupId) ?? 0) + 1;
    summarySeqRef.current.set(groupId, seq);
    setClipSummaries((prev) =>
      prev[groupId]?.state === "ready" ? prev : { ...prev, [groupId]: { state: "loading" } },
    );
    void mediaClipSummary(groupId)
      .then((summary) => {
        if (!mountedRef.current || summarySeqRef.current.get(groupId) !== seq) return;
        setClipSummaries((prev) => ({ ...prev, [groupId]: { state: "ready", summary } }));
      })
      .catch(() => {
        if (!mountedRef.current || summarySeqRef.current.get(groupId) !== seq) return;
        setClipSummaries((prev) => ({ ...prev, [groupId]: { state: "failed" } }));
      });
  }, []);

  // 组被删除、合并或换房间后让旧摘要失效，在途请求返回时会被序号挡住。
  const forgetSummary = useCallback((groupId: string) => {
    summarySeqRef.current.set(groupId, (summarySeqRef.current.get(groupId) ?? 0) + 1);
    setClipSummaries((prev) => {
      if (!(groupId in prev)) return prev;
      const next = { ...prev };
      delete next[groupId];
      return next;
    });
  }, []);

  // 打开回放（含切到另一场）时按需检测该场交界；列表加载、翻页不触发。
  useEffect(() => {
    if (!playingGroupId) return;
    const item = playingRef.current?.item;
    const multi = (item?.clipCount ?? 1) > 1 || Boolean(item?.groupId && item.groupId !== item.id);
    if (multi) requestClipSummary(playingGroupId);
  }, [playingGroupId, requestClipSummary]);

  // 换直播间时丢弃上一房间的摘要与确认框，并让在途结果失效。
  useEffect(() => {
    summarySeqRef.current.clear();
    mergeSeqRef.current += 1;
    setClipSummaries((prev) => (Object.keys(prev).length === 0 ? prev : {}));
    setMergeConfirm(null);
    setMergeSubmitting(false);
  }, [hostId]);

  // 剧院是覆盖层，打开后把焦点收进来并启用焦点陷阱；否则空格或 Tab 会落到背景页面。
  const theaterOpen = Boolean(playing);
  useEffect(() => {
    if (!theaterOpen) {
      setInfoOpen(false);
      setOverlayWithChat(false);
      return;
    }
    if (!isTauri()) return;
    const win = getCurrentWindow();
    const controller = createWorkspaceFullscreen(win, (next) => {
      fullscreenRef.current = next;
      setFullscreen(next);
    }, notify.error);
    workspace.current = controller;
    const unlisten = win.onResized(controller.sync);
    void controller.sync();
    return () => {
      workspace.current = null;
      fullscreenRef.current = false;
      setFullscreen(false);
      controller.dispose();
      void unlisten.then((off) => off()).catch(() => undefined);
    };
  }, [theaterOpen, notify]);
  useEffect(() => {
    if (!theaterOpen || !theaterRef.current) return;
    return activateFocusTrap(theaterRef.current);
  }, [theaterOpen]);
  useEffect(() => {
    if (!playingItemId) return;
    // 切片段/切版本时焦点已经在剧院里，不要再抢走按钮焦点。
    const active = document.activeElement;
    if (active instanceof HTMLElement && theaterRef.current?.contains(active)) return;
    theaterRef.current?.focus();
  }, [playingItemId]);

  useEffect(() => {
    const item = playing?.item;
    if (!item) {
      setDetailFiles([]);
      return;
    }
    let alive = true;
    void mediaFiles(item.id)
      .then((files) => {
        if (alive) setDetailFiles(files);
      })
      .catch(() => {
        if (alive) setDetailFiles([]);
      });
    return () => {
      alive = false;
    };
  }, [
    playing?.item.id,
    playing?.item.path,
    playing?.item.postState,
    playing?.item.burnState,
    playing?.item.burnPath,
    playing?.item.sourceDeleted,
    playing?.item.hasSource,
    playing?.item.hasFile,
    playing?.item.hasBurn,
  ]);

  const loadDanmakuWindow = useCallback((positionMs: number) => {
    if (!trackSource || !playingItemId || danmakuLoadingRef.current) return;
    const seq = ++danmakuSeqRef.current;
    // 播放器上报的是毫秒浮点数；IPC 的 fromMs/toMs 是 i64。
    const position = Math.round(positionMs);
    const from = Math.max(0, position - DANMAKU_WINDOW_MS);
    const to = position + DANMAKU_WINDOW_MS;
    danmakuLoadingRef.current = true;
    setDanmakuLoading(true);
    void mediaDanmaku(playingItemId, from, to, playingVariant)
      .then((messages) => {
        if (seq !== danmakuSeqRef.current) return;
        setLoadedWindow({ source: trackSource, from, to, messages, failed: false });
      })
      .catch(() => {
        // 失败也推进窗口，否则同一位置会让每个播放事件都重试。
        if (seq !== danmakuSeqRef.current) return;
        setLoadedWindow({ source: trackSource, from, to, messages: [], failed: true });
      })
      .finally(() => {
        if (seq !== danmakuSeqRef.current) return;
        danmakuLoadingRef.current = false;
        setDanmakuLoading(false);
      });
  }, [playingItemId, playingVariant, trackSource]);

  // 先对齐播放时钟。仅轨道路径变化时仍从当前播放位置读取。
  useLayoutEffect(() => {
    const position = (playing?.playback.startMs ?? 0) + (playing?.playback.offsetMs ?? 0);
    playPositionRef.current = position;
    setPlayPosition(position);
  }, [playing?.playbackId, playing?.playback.startMs, playing?.playback.offsetMs]);

  useLayoutEffect(() => {
    setLoadedWindow(null);
    setDanmakuLoading(false);
    loadDanmakuWindow(playPositionRef.current);
    return () => {
      ++danmakuSeqRef.current;
      danmakuLoadingRef.current = false;
    };
  }, [loadDanmakuWindow]);

  // 判定是否需要重新读取时也要看已越界的窗口，否则远距离跳转后无法恢复。
  useEffect(() => {
    if (!loadedWindow || loadedWindow.source !== trackSource || danmakuLoading) return;
    const needsEarlier =
      loadedWindow.from > 0 && playPosition < loadedWindow.from + DANMAKU_MARGIN_MS;
    const needsLater = playPosition > loadedWindow.to - DANMAKU_MARGIN_MS;
    if (needsEarlier || needsLater) loadDanmakuWindow(playPosition);
  }, [playPosition, trackSource, loadedWindow, danmakuLoading, loadDanmakuWindow]);

  // 搜索防抖：每敲一个字都查一次库没必要。
  useEffect(() => {
    const timer = window.setTimeout(() => setKeyword(query.trim()), 220);
    return () => window.clearTimeout(timer);
  }, [query]);

  // 本地库通常几十毫秒就返回；骨架屏延迟出现，避免加载太快时闪一下再消失。
  useEffect(() => {
    if (!loading) {
      setShowSkeleton(false);
      return;
    }
    const timer = window.setTimeout(() => setShowSkeleton(true), 140);
    return () => window.clearTimeout(timer);
  }, [loading]);

  const loadFiles = useCallback(
    async (offset: number, options?: { silent?: boolean; keepDepth?: boolean }) => {
      if (!hostId) return false;
      if (!isTauri()) {
        setLoading(false);
        return true;
      }
      const seq = ++loadSeq.current;
      const silent = Boolean(options?.silent);
      const keepDepth = offset === 0 && Boolean(options?.keepDepth);
      const limit = keepDepth ? Math.max(PAGE_SIZE, loadedRowsRef.current) : PAGE_SIZE;
      if (offset > 0) setLoadingMore(true);
      else if (!silent) setLoading(true);
      try {
        const page = await mediaList({
          query: keyword || null,
          roomId: hostId,
          days: range || null,
          onlyDanmaku,
          sort,
          limit,
          offset,
        });
        if (seq !== loadSeq.current) return false;
        let withThumbs = page.items.map((item) => ({
          ...item,
          thumbnailUrl: item.thumbnailUrl ?? thumbsRef.current.get(item.id) ?? null,
        }));
        if (keepDepth && !keyword && !range && !onlyDanmaku && expandedGroupIdsRef.current.size > 0) {
          const groupIds = Array.from(expandedGroupIdsRef.current);
          const extraGroups = await Promise.all(
            groupIds.map((groupId) => mediaGroupClips(groupId).catch(() => [])),
          );
          if (seq !== loadSeq.current) return false;
          const byId = new Map(withThumbs.map((item) => [item.id, item]));
          for (const clips of extraGroups) {
            for (const clip of clips) {
              if (!byId.has(clip.id)) {
                byId.set(clip.id, {
                  ...clip,
                  thumbnailUrl: clip.thumbnailUrl ?? thumbsRef.current.get(clip.id) ?? null,
                });
              }
            }
          }
          withThumbs = Array.from(byId.values());
        }
        setItems((prev) => {
          if (offset === 0) return withThumbs;
          // 「+N」可能已经提前补进了这一页的片段，按 id 去重，避免卡片重复。
          const byId = new Map(prev.map((item) => [item.id, item]));
          for (const item of withThumbs) byId.set(item.id, item);
          return Array.from(byId.values());
        });
        setPlaying((prev) => {
          if (!prev) return prev;
          const fresh = withThumbs.find((item) => item.id === prev.item.id);
          return fresh ? { ...prev, item: fresh } : prev;
        });
        setLoadedRows((prev) => (offset > 0 ? prev + page.items.length : page.items.length));
        setTotal(page.total);
        if (offset === 0) setLibraryRevision((revision) => revision + 1);
        return true;
      } catch (err) {
        if (!silent) notify.error(err);
        return false;
      } finally {
        if (seq === loadSeq.current) {
          // 无论本次是否为静默请求，作为最后一次请求结束时都收口 loading，
          // 避免后台静默刷新抢占手动刷新后导致 loading 永久卡在 true。
          setLoading(false);
          if (!silent && !hasLoadedRef.current) {
            hasLoadedRef.current = true;
            setHasLoaded(true);
          }
          setLoadingMore(false);
        }
      }
    },
    [hostId, keyword, range, onlyDanmaku, sort, notify],
  );

  // 剧院导航覆盖整场，包括其他分页及不符合列表筛选的片段。
  useEffect(() => {
    if (!playingGroupId) {
      setTheaterGroup(null);
      return;
    }
    let disposed = false;
    void mediaGroupClips(playingGroupId).then((clips) => {
      if (disposed) return;
      const ordered = [...clips].sort((a, b) => a.clipIndex - b.clipIndex || a.startedAt - b.startedAt);
      setTheaterGroup({ id: playingGroupId, clips: ordered });
      setPlaying((prev) => {
        const fresh = prev && ordered.find((clip) => clip.id === prev.item.id);
        return fresh && prev ? { ...prev, item: fresh } : prev;
      });
    }).catch(() => {
      // 读组失败仍可通过已加载的片段导航；下次媒体库刷新会重试。
    });
    return () => { disposed = true; };
  }, [playingGroupId, libraryRevision]);

  // 无筛选时可以从卡片补齐整组；有筛选时只从筛选结果继续分页。
  const filtered = Boolean(keyword || range || onlyDanmaku);
  const loadGroupClips = useCallback(
    async (group: MediaGroup) => {
      if (filtered) return;
      const seq = loadSeq.current;
      setGroupLoading(group.id);
      try {
        const clips = await mediaGroupClips(group.id);
        if (seq !== loadSeq.current) return;
        expandedGroupIdsRef.current.add(group.id);
        const withThumbs = clips.map((clip) => ({
          ...clip,
          thumbnailUrl: clip.thumbnailUrl ?? thumbsRef.current.get(clip.id) ?? null,
        }));
        setItems((prev) => {
          const byId = new Map(prev.map((item) => [item.id, item]));
          for (const clip of withThumbs) byId.set(clip.id, clip);
          return Array.from(byId.values());
        });
        // 组展开后补齐全组，按需请求整场交界摘要。
        requestClipSummary(group.id);
      } catch (err) {
        notify.error(err);
      } finally {
        setGroupLoading((current) => current === group.id ? null : current);
      }
    },
    [filtered, notify, requestClipSummary],
  );

  useEffect(() => {
    expandedGroupIdsRef.current.clear();
    loadedRowsRef.current = 0;
    if (!hostId) {
      setLoading(false);
      return;
    }
    void loadFiles(0);
  }, [loadFiles, hostId]);

  // 启动后的崩溃恢复合并在后台跑完时会改文件路径/大小，静默刷新保留当前分页与展开态。
  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    let dispose: (() => void) | undefined;
    let timer: number | undefined;
    void onMediaChanged(() => {
      if (disposed) return;
      if (timer !== undefined) window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        timer = undefined;
        if (!disposed) void loadFiles(0, { silent: true, keepDepth: true });
      }, 250);
    })
      .then((off) => {
        // 订阅应答可能晚于卸载：此时清理函数还没拿到 off，必须在这里补解绑。
        if (disposed) off();
        else dispose = off;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      if (timer !== undefined) window.clearTimeout(timer);
      dispose?.();
    };
  }, [hostId, loadFiles]);

  // 同一批缩略图只遍历一次已加载条目。限制事件先于列表返回时的临时缓存。
  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    let dispose: (() => void) | undefined;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const pending = new Map<string, string>();
    const flush = () => {
      timer = undefined;
      const batch = new Map(pending);
      pending.clear();
      setItems(prev => applyThumbnails(prev, batch));
    };
    void onMediaThumb(({ sessionId, url }) => {
      if (disposed) return;
      const cache = thumbsRef.current;
      cache.set(sessionId, url);
      if (cache.size > 512) cache.delete(cache.keys().next().value!);
      pending.set(sessionId, url);
      timer ??= setTimeout(flush, 50);
    })
      .then((off) => {
        if (disposed) off();
        else dispose = off;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      clearTimeout(timer);
      dispose?.();
    };
  }, []);

  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    let dispose: (() => void) | undefined;
    const timers = new Set<number>();
    void onPostProgress((one) => {
      // 合并运行时的 sessionId 是取消标识，不属于媒体库条目。
      if (disposed || one.sessionId.startsWith("merge:")) return;
      setPostJobs((prev) => ({ ...prev, [one.sessionId]: one }));
      if (one.state === "done" || one.state === "cancelled") {
        setPostJobs((prev) => {
          const next = { ...prev };
          delete next[one.sessionId];
          return next;
        });
      }
      // 事件比 DB 提交早：等落库后再静默刷新，保留分页深度与展开状态。
      if (one.state === "done" || one.state === "failed" || one.state === "cancelled") {
        const timer = window.setTimeout(() => {
          timers.delete(timer);
          void loadFiles(0, { silent: true, keepDepth: true });
        }, 500);
        timers.add(timer);
      }
    })
      .then((off) => {
        if (disposed) off();
        else dispose = off;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      dispose?.();
      for (const timer of timers) window.clearTimeout(timer);
    };
  }, [hostId, loadFiles]);

  // 离开房间录制文件页时把回放停掉：缓存目录要清，不能留 ffmpeg 在后台。
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      autoNextGateRef.current?.invalidate();
      desiredPlayRef.current = null;
      playSeqRef.current += 1;
      const current = playingRef.current;
      if (current) void mediaStop(current.item.id).catch(() => undefined);
    };
  }, []);

  const changeVolume = (next: number) => {
    const value = Math.min(1, Math.max(0, next));
    setVolume(value);
    try {
      window.localStorage.setItem(VOLUME_KEY, String(value));
    } catch {
      // 隐私模式下写不进去，只影响下次启动的默认值。
    }
  };

  // 后端按片段返回；同一场的片段聚成一张卡片，避免媒体库被同标题刷屏。
  const groups = useMemo(() => {
    const map = new Map<string, MediaItem[]>();
    for (const item of items) {
      const key = item.groupId || item.id;
      const list = map.get(key);
      if (list) list.push(item);
      else map.set(key, [item]);
    }
    return [...map.entries()].map(([id, clips]) => {
      const ordered = [...clips].sort(
        (a, b) => a.clipIndex - b.clipIndex || a.startedAt - b.startedAt,
      );
      const primary = ordered[0];
      const clipCount = Math.max(1, primary.clipCount || ordered.length);
      const specsMixed =
        primary.mediaKind !== "merge" && (clipCount > 1 || ordered.length > 1)
          ? ordered.some((clip) => clip.groupSpecMixed === true)
          : undefined;
      return {
        id,
        clips: ordered,
        primary,
        size: ordered.reduce((sum, clip) => sum + Math.max(0, clip.size), 0),
        durationMs: ordered.reduce((sum, clip) => sum + Math.max(0, clip.durationMs), 0),
        danmakuCount: ordered.reduce((sum, clip) => sum + Math.max(0, clip.danmakuCount), 0),
        clipCount,
        specsMixed,
      } satisfies MediaGroup;
    });
  }, [items]);

  // 只对当前可见的分组（以及剧院中打开的那一场）查询录制报告；一次批量请求，随报告事件刷新。
  const reportGroupIds = useMemo(() => {
    const ids = groups.map((group) => group.id);
    if (playingGroupId && !ids.includes(playingGroupId)) ids.push(playingGroupId);
    return ids;
  }, [groups, playingGroupId]);
  // 事件可能带组 ID 或会话 ID；属于某个可见分组片段时，刷新该分组的报告。
  const resolveReportEventIds = useCallback(
    (changedId: string) => {
      const ids = [changedId];
      const matched = groups.find((group) => group.clips.some((clip) => clip.id === changedId));
      if (matched && !ids.includes(matched.id)) ids.push(matched.id);
      if (
        theaterGroup &&
        theaterGroup.clips.some((clip) => clip.id === changedId) &&
        !ids.includes(theaterGroup.id)
      ) {
        ids.push(theaterGroup.id);
      }
      return ids;
    },
    [groups, theaterGroup],
  );
  const recordingReportsByGroup = useRecordingReports(reportGroupIds, {
    expandChangedIds: resolveReportEventIds,
  });
  const theaterReport = playingGroupId ? recordingReportsByGroup[playingGroupId] : undefined;
  const theaterClipCount = Math.max(
    playing?.item.clipCount ?? 1,
    playingGroupId
      ? (theaterGroup?.id === playingGroupId ? theaterGroup.clips.length : 0) ||
          (groups.find((group) => group.id === playingGroupId)?.clips.length ?? 0)
      : 0,
    1,
  );

  const playGroup = theaterGroup && theaterGroup.id === playingGroupId
    ? theaterGroup
    : groups.find((group) => group.id === playingGroupId);
  const clipTotal = playing ? replayClipTotal(playing.item, playGroup?.clips ?? []) : 0;
  const clipNumber = playing ? playing.item.clipIndex + 1 : 0;
  const clipPosition = t("media.clipOf", { n: clipNumber, total: clipTotal });
  const playClipIndex = playGroup && playing
    ? playGroup.clips.findIndex((clip) => clip.id === playing.item.id)
    : -1;
  // 跳过缺文件的片段：否则点一下“上一段/下一段”会关掉正在播的画面再报错。
  const stepClip = (step: -1 | 1) => {
    if (!playGroup || playClipIndex < 0) return null;
    for (let index = playClipIndex + step; index >= 0 && index < playGroup.clips.length; index += step) {
      if (manualReplayVariant(playGroup.clips[index])) return playGroup.clips[index];
    }
    return null;
  };
  const prevClip = stepClip(-1);
  const nextClip = stepClip(1);
  // 中间缺文件时 stepClip 会跳段；非紧邻片段不允许继承跳过资格。
  const nextClipIsDirect = Boolean(
    nextClip &&
      playGroup &&
      playClipIndex >= 0 &&
      playGroup.clips[playClipIndex + 1]?.id === nextClip.id,
  );
  const autoNextNoticeForPlaying =
    playing && autoNextNotice?.playbackId === playing.playbackId ? autoNextNotice : null;
  // 自动切段停在本段后的手动入口：失败时仍可手动重试下一段；缺件/未就绪时
  // 手动选择其他可用分段（不替用户自动跳过，只作为明确点击的目标）。
  const autoNextManualTarget = (() => {
    if (!autoNextNoticeForPlaying || !playing || !playGroup || playClipIndex < 0) return null;
    if (autoNextNoticeForPlaying.kind === "failed") return nextClip;
    for (let index = playClipIndex + 1; index < playGroup.clips.length; index += 1) {
      const clip = playGroup.clips[index];
      if (clip.clipIndex <= playing.item.clipIndex) continue;
      if (isAutoNextClipReady(clip) || (!clip.hasFile && manualReplayVariant(clip))) return clip;
    }
    return null;
  })();
  const autoNextManualDirect = Boolean(
    autoNextManualTarget &&
      playing &&
      autoNextManualTarget.clipIndex === playing.item.clipIndex + 1 &&
      (autoNextManualTarget.groupId || autoNextManualTarget.id) ===
        (playing.item.groupId || playing.item.id),
  );
  // 只有同组多段原片才提供「整场」汇总；合并成片与单段录像只展示自身的归档。
  const playingCanWhole = Boolean(
    playing &&
      ((playing.item.clipCount ?? 1) > 1 ||
        Boolean(playing.item.groupId && playing.item.groupId !== playing.item.id) ||
        (playGroup?.clips.length ?? 0) > 1),
  );

  // 只允许针对当前房间、当前回放的确认。自然连播和切版本同样会更换 playbackId。
  useLayoutEffect(() => {
    if (!removal) return;
    const stale = removal.kind === "forget"
      ? theaterOpen
      : !infoOpen || playing?.playbackId !== removal.playbackId;
    if (stale || removal.item.roomId !== hostId) changeRemoval(null);
  }, [removal, theaterOpen, infoOpen, playing?.playbackId, hostId, changeRemoval]);

  const playingPostJob = playing ? postJobs[playing.item.id] : undefined;
  const burnedVariant = playing?.variant === "burn";
  const playingSpecLabel = playing ? mediaSpecLabel(clipSpecInput(playing.item)) : "";
  const playingHeaderSpecLabel = burnedVariant
    ? t("media.originalSpecInline", { spec: playingSpecLabel })
    : playingSpecLabel;
  // 播放信息只展示当前媒体源已确认的统计；换段/换版本/换流后旧快照不再匹配。
  const displayedPlaybackStats =
    playbackInfoOpen && playbackStats && playbackStats.sourceKey === playingSourceKey
      ? playbackStats.stats
      : null;
  const playbackInfoRows = replayPlaybackInfoRows(displayedPlaybackStats);
  const playingDurationMs = playing
    ? playing.playback.durationMs > 0
      ? playing.playback.durationMs
      : playing.item.durationMs
    : 0;
  // 按当前播放版本展示对应文件大小（主文件/源封装/烧录版），避免顶栏与详情文件区矛盾（R-02）。
  const playingSize = useMemo(() => {
    if (!playing) return 0;
    const matched = detailFiles.find(
      (file) =>
        file.role === playing.variant &&
        file.state === "present" &&
        file.exists &&
        file.size > 0,
    );
    return matched ? matched.size : playing.item.size;
  }, [playing, detailFiles]);
  const hasInput = Boolean(playing && hasOriginalVideo(playing.item));
  const fallbackFile = playing && !detailFiles.length
    ? playing.item.hasFile
      ? { label: "media.mainFile", path: playing.item.path }
      : playing.item.hasSource
        ? { label: "media.sourceFile", path: playing.item.sourcePath }
        : { label: "media.burnVariant", path: playing.item.burnPath }
    : null;
  const canRetryPost = Boolean(
    playing && (playing.item.postState === "failed" || playing.item.postState === "cancelled"),
  );
  const canRetryBurn = hasInput && Boolean(
    playing && (playing.item.burnState === "failed" || playing.item.burnState === "cancelled"),
  );
  const canDeleteSource = Boolean(
    playing && playing.item.hasFile && playing.item.hasSource && playing.item.sourcePath !== playing.item.path,
  );
  const isMac = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
  const isWin = isTauri() && /Windows/.test(navigator.userAgent);
  const revealLabel = t(isMac ? "media.revealFinder" : "media.revealFolder");

  const stopPlayback = useCallback(async (id: string) => {
    await mediaStop(id).catch(() => undefined);
  }, []);

  const restorePlayFocus = useCallback(() => {
    const target = playTriggerRef.current;
    playTriggerRef.current = null;
    if (!target?.isConnected) return;
    window.requestAnimationFrame(() => {
      if (target.isConnected) target.focus({ preventScroll: true });
    });
  }, []);

  const closePlay = useCallback(async () => {
    const current = playingRef.current;
    playSeqRef.current += 1;
    desiredPlayRef.current = null;
    finishedWatchRef.current = null;
    invalidateAutoNext();
    setPlayBusy(null);
    setPlaying(null);
    changeRemoval(null);
    if (current) await stopPlayback(current.item.id);
  }, [changeRemoval, invalidateAutoNext, stopPlayback]);

  // 等 React 把剧院卸掉后再还焦点；在 closePlay 里同步还焦点会被 portal 卸载覆盖。
  useEffect(() => {
    if (hadPlayingRef.current && !playing) restorePlayFocus();
    hadPlayingRef.current = Boolean(playing);
  }, [playing, restorePlayFocus]);

  // 迟到/失效的回放结果只允许停自己，不能覆盖后一次点击打开的播放器。
  const acceptPlayback = (
    item: MediaItem,
    variant: PlaybackVariant,
    seq: number,
  ): boolean => {
    const desired = desiredPlayRef.current;
    const stale =
      !mountedRef.current ||
      seq !== playSeqRef.current ||
      desired?.seq !== seq ||
      desired.id !== item.id ||
      desired?.variant !== variant;
    if (!stale) return true;
    if (!mountedRef.current || !desired || desired.id !== item.id) {
      void mediaStop(item.id).catch(() => undefined);
    } else if (desired.variant !== variant) {
      // 快速 main→burn→source：同一条录像的旧变体已经打开但不再是目标，
      // 必须停掉，否则每次切换都会在 LocalPlayer 里泄漏一个 HLS 槽。
      void mediaStopVariant(item.id, variant).catch(() => undefined);
    }
    return false;
  };

  const requestPlayback = (...args: Parameters<typeof mediaPlay>) => {
    const request = mediaPlay(...args);
    playRequestsRef.current.add(request);
    return request.finally(() => playRequestsRef.current.delete(request));
  };

  // 仅在接受本次回放请求后同步主文件校准值，避免旧请求覆盖新版本。
  // 当前项、列表和剧院分段须保持一致，否则连播复查会将本次校准误判为换文件。
  const syncPlaybackDuration = (item: MediaItem, variant: PlaybackVariant, playback: Playback) => {
    const synced = clipWithPlaybackDuration(item, variant, playback.durationMs);
    if (synced === item) return item;
    const update = (clips: MediaItem[]) =>
      clips.map((clip) => clip.id === item.id ? { ...clip, durationMs: synced.durationMs } : clip);
    setItems(update);
    setTheaterGroup((prev) => prev ? { ...prev, clips: update(prev.clips) } : prev);
    return synced;
  };

  const openPlay = async (
    item: MediaItem,
    variant: PlaybackVariant = "main",
    trigger?: HTMLElement | null,
  ) => {
    if (theaterWriteRef.current) return;
    invalidateAutoNext();
    if (!playing) {
      const active = document.activeElement;
      const candidate =
        trigger ?? (active instanceof HTMLElement ? active : null);
      if (candidate && !theaterRef.current?.contains(candidate)) {
        playTriggerRef.current = candidate;
      }
    }
    if (playing && playing.item.id === item.id && playing.variant === variant) {
      await closePlay();
      return;
    }
    if (playing) {
      const previous = playing.item.id;
      finishedWatchRef.current = null;
      setPlaying(null);
      await stopPlayback(previous);
    }
    setPlayBusy(item.id);
    changeRemoval(null);
    const seq = ++playSeqRef.current;
    desiredPlayRef.current = { id: item.id, variant, seq };
    try {
      const playback = await requestPlayback(item.id, null, variant);
      if (!acceptPlayback(item, variant, seq)) return;
      const syncedItem = syncPlaybackDuration(item, variant, playback);
      finishedWatchRef.current = null;
      setPlaying({
        item: syncedItem,
        playback,
        variant,
        playbackId: nextPlaybackSessionId(),
        skipNotice: null,
        retainNotice: null,
      });
    } catch (err) {
      // 已被后续点击取代的旧 mediaPlay 失败只静默丢弃，不弹错误也不改写当前播放态。
      if (seq === playSeqRef.current) {
        desiredPlayRef.current = null;
        notify.error(err, t("media.playFailed"));
      }
    } finally {
      if (seq === playSeqRef.current) setPlayBusy(null);
    }
  };

  // 剧院上/下一段：不先 setPlaying(null)。保持播放器与 theaterGroup 挂载，
  // 新一段准备好后再替换，避免中间闪空、二次拉库和“点到缺文件片段就关播放”。
  // 只有显式标为 allowOverlap 的手动相邻下一段，才消费已看完的连续尾部范围。
  const switchClip = async (
    item: MediaItem,
    options?: {
      /** 指定回放点优先于相邻段的连播重合逻辑，包括第 0 毫秒。 */
      jump?: { positionMs: number; startPaused: boolean };
      allowOverlap?: boolean;
      manualNext?: boolean;
      autoNext?: AutoNextSwitchContext;
    },
  ) => {
    const auto = options?.autoNext;
    const autoStillActive = (): boolean =>
      !auto || (auto.isActive() && autoNextClipVersion(item) === auto.nextVersion);
    if (theaterWriteRef.current) {
      if (auto && auto.isActive()) {
        setAutoNextNotice({ kind: "failed", playbackId: auto.token.playbackId });
      }
      return;
    }
    if (auto) {
      if (!autoStillActive()) return;
    } else {
      invalidateAutoNext();
    }
    const previous = playingRef.current;
    const preferred = previous?.variant ?? "main";
    const variant = auto ? pickAutoNextVariant(preferred, item) : manualReplayVariant(item, preferred);
    if (!variant) return;
    if (!previous || previous.item.id === item.id) {
      if (auto) return;
      await openPlay(item, variant);
      return;
    }
    if (
      auto &&
      (previous.playbackId !== auto.token.playbackId ||
        previous.item.id !== auto.token.previousItemId ||
        previous.variant !== auto.token.previousVariant)
    ) {
      return;
    }
    const previousId = previous.item.id;
    const adjacent =
      !options?.jump && Boolean(options?.allowOverlap) &&
      item.clipIndex === previous.item.clipIndex + 1 &&
      (item.groupId || item.id) === (previous.item.groupId || previous.item.id);
    if (auto && !adjacent) {
      if (autoStillActive()) {
        setAutoNextNotice({ kind: "failed", playbackId: auto.token.playbackId });
      }
      return;
    }
    const finished = finishedWatchRef.current;
    const canUseFinished =
      adjacent &&
      finished !== null &&
      finished.completed &&
      finished.playbackId === previous.playbackId &&
      finished.itemId === previousId &&
      finished.variant === previous.variant &&
      (!auto || finished === auto.token.finished);
    const watched =
      canUseFinished && finished && finished.tailStartMs !== null && finished.tailEndMs !== null
        ? {
            playbackId: finished.playbackId,
            durationMs: finished.durationMs,
            tailStartMs: finished.tailStartMs,
            tailEndMs: finished.tailEndMs,
          }
        : null;
    setPlayBusy(item.id);
    changeRemoval(null);
    const seq = ++playSeqRef.current;
    desiredPlayRef.current = { id: item.id, variant, seq };
    const restoreOwnDesired = () => retainCurrentPlayback(seq);
    const stopUnusedAutoPlayback = (playback: Playback | null | undefined) => {
      if (playback) void mediaStopVariant(item.id, variant).catch(() => undefined);
      restoreOwnDesired();
    };
    try {
      if (auto && !autoStillActive()) {
        restoreOwnDesired();
        return;
      }
      let skipMs = 0;
      let overlapZero = false;
      if (watched) {
        // 只有两边都是已核验的主文件，才允许后端核对重合并跳过；
        // 源封装/烧录版不借用主文件偏移，直接从下一段开头播放。
        if (previous.variant === "main" && variant === "main") {
          try {
            const candidate = await mediaOverlap(previousId, item.id, previous.variant, variant);
            if (seq !== playSeqRef.current || !mountedRef.current) return;
            if (auto && !autoStillActive()) {
              restoreOwnDesired();
              return;
            }
            overlapZero = !(candidate > 0);
            // 等待后端确认期间若用户回拖、重播或换段，旧资格立即作废。
            const still = finishedWatchRef.current;
            if (
              still &&
              still.playbackId === watched.playbackId &&
              still.itemId === previousId &&
              still.variant === previous.variant &&
              still.tailStartMs === watched.tailStartMs &&
              still.tailEndMs === watched.tailEndMs
            ) {
              skipMs = resolveSafeOverlapMs(candidate, watched, item.durationMs);
            }
          } catch {
            // 确认失败按无重合处理，从下一段开头播放。
            skipMs = 0;
          }
          if (seq !== playSeqRef.current || !mountedRef.current) return;
          if (auto && !autoStillActive()) {
            restoreOwnDesired();
            return;
          }
        }
      }

      let retainNotice: RetainNotice | null = null;
      // 只有正常看完、主动点下一段、切主文件且重合未被跳过（mediaOverlap=0）时，
      // 才询问后端该交界是否因弹幕保护而保留；整场有确认重合时也不自行归因为弹幕。
      if (
        watched &&
        finished &&
        finishedWatchRef.current === finished &&
        options?.manualNext &&
        variant === "main" &&
        skipMs === 0 &&
        overlapZero
      ) {
        const groupId = previous.item.groupId || previous.item.id;
        const cachedSummary =
          clipSummaries[groupId]?.state === "ready" ? clipSummaries[groupId].summary : null;
        let summary = cachedSummary;
        if (!summary) {
          try {
            summary = await mediaClipSummary(groupId);
          } catch {
            summary = null;
          }
          if (seq !== playSeqRef.current || !mountedRef.current) return;
        }
        const confirmedOverlap = Boolean(
          summary && summary.complete && summary.confirmed > 0 && summary.overlapMs > 0,
        );
        if (confirmedOverlap) {
          const protectedBoundary = supportsChat && await mediaChatProtected(previousId, item.id).catch(() => false);
          if (seq !== playSeqRef.current || !mountedRef.current) return;
          if (finishedWatchRef.current === finished) {
            retainNotice = resolveRetainNotice({
              manualNext: true,
              variant,
              skippedMs: skipMs,
              confirmedOverlap,
              chatProtected: protectedBoundary,
              prevClip: previous.item.clipIndex + 1,
              nextClip: item.clipIndex + 1,
            });
          }
        }
      }

      let playback: Playback | null = null;
      let appliedSkipMs = 0;
      if (skipMs > 0) {
        try {
          playback = await requestPlayback(item.id, skipMs, variant);
        } catch {
          // 指定位置打不开时退回从头请求；旧播放页在新请求成功前保持不动。
          playback = null;
        }
        if (playback && !acceptPlayback(item, variant, seq)) return;
        if (seq !== playSeqRef.current || !mountedRef.current) return;
        if (auto && !autoStillActive()) {
          stopUnusedAutoPlayback(playback);
          return;
        }
        if (playback &&
            playback.sessionId === item.id &&
            Math.abs(playback.startMs + playback.offsetMs - skipMs) <= 1 &&
            finishedWatchRef.current === finished &&
            playback.durationMs > skipMs) {
          appliedSkipMs = skipMs;
        } else {
          playback = null;
        }
      }
      if (!playback) {
        playback = await requestPlayback(item.id, options?.jump?.positionMs ?? null, variant);
        if (!acceptPlayback(item, variant, seq)) return;
        if (auto && !autoStillActive()) {
          stopUnusedAutoPlayback(playback);
          return;
        }
      }
      if (seq !== playSeqRef.current || !mountedRef.current) {
        if (playback) void mediaStopVariant(item.id, variant).catch(() => undefined);
        restoreOwnDesired();
        return;
      }
      if (auto && (!autoStillActive() || finishedWatchRef.current !== finished)) {
        stopUnusedAutoPlayback(playback);
        return;
      }
      const resolved: Playback = playback;
      if (options?.jump && replayTarget(options.jump.positionMs, resolved.durationMs) === null) {
        await mediaStopVariant(item.id, variant).catch(() => undefined);
        if (seq !== playSeqRef.current) return;
        restoreOwnDesired();
        notify.error(t("media.chat.unavailable"));
        return;
      }
      const syncedItem = syncPlaybackDuration(item, variant, resolved);
      const newPlaybackId = nextPlaybackSessionId();
      finishedWatchRef.current = null;
      setAutoNextNotice(null);
      setPlaying({
        item: syncedItem,
        playback: resolved,
        variant,
        playbackId: newPlaybackId,
        startPaused: options?.jump?.startPaused,
        skipNotice: appliedSkipMs > 0 ? { skippedMs: appliedSkipMs } : null,
        retainNotice: appliedSkipMs > 0 ? null : retainNotice,
      });
      // 自动切段不阻塞下一段起播：已确认重合但未跳过时，稍后在后台核对
      // 是否确因弹幕保护保留，只更新本段的保留说明，不再改变播放位置。
      if (
        auto &&
        watched &&
        appliedSkipMs === 0 &&
        variant === "main" &&
        previous.variant === "main" &&
        overlapZero
      ) {
        const groupId = previous.item.groupId || previous.item.id;
        const prevClipNumber = previous.item.clipIndex + 1;
        const nextClipNumber = item.clipIndex + 1;
        void (async () => {
          let summary: Awaited<ReturnType<typeof mediaClipSummary>> | null = null;
          try {
            summary = await mediaClipSummary(groupId);
          } catch {
            return;
          }
          if (!summary || !summary.complete || summary.confirmed <= 0 || summary.overlapMs <= 0) {
            return;
          }
          let protectedBoundary = false;
          try {
            protectedBoundary = supportsChat && await mediaChatProtected(previousId, item.id);
          } catch {
            return;
          }
          if (!mountedRef.current) return;
          const live = playingRef.current;
          if (
            !live ||
            live.playbackId !== newPlaybackId ||
            live.item.id !== item.id ||
            live.variant !== variant ||
            live.skipNotice
          ) {
            return;
          }
          const notice = resolveRetainNotice({
            manualNext: false,
            autoNext: true,
            variant,
            skippedMs: 0,
            confirmedOverlap: true,
            chatProtected: protectedBoundary,
            prevClip: prevClipNumber,
            nextClip: nextClipNumber,
          });
          if (!notice) return;
          setPlaying((prev) =>
            prev && prev.playbackId === newPlaybackId
              ? { ...prev, retainNotice: prev.retainNotice ?? notice }
              : prev,
          );
        })();
      }
      await mediaStop(previousId).catch(() => undefined);
    } catch (err) {
      if (seq === playSeqRef.current) {
        restoreOwnDesired();
        if (auto) {
          if (mountedRef.current && autoStillActive()) {
            setAutoNextNotice({ kind: "failed", playbackId: auto.token.playbackId });
          }
        } else {
          notify.error(err, t("media.playFailed"));
        }
      }
    } finally {
      if (seq === playSeqRef.current) setPlayBusy(null);
    }
  };

  // 同一个抽屉里切主文件/源封装/烧录版：先打开目标变体，成功后再停旧变体；
  // 目标文件缺失时保留当前画面，不能把用户正在看的流先拆掉。
  const switchVariant = async (variant: PlaybackVariant) => {
    if (theaterWriteRef.current || !playing || playing.variant === variant) return;
    invalidateAutoNext();
    const item = playing.item;
    const previousVariant = playing.variant;
    const { positionMs, startPaused } = replayControls.current?.variantStart(playPositionRef.current) ?? {
      positionMs: Math.round(playPositionRef.current),
      startPaused: !videoPlayingRef.current,
    };
    setPlayBusy(item.id);
    changeRemoval(null);
    const seq = ++playSeqRef.current;
    desiredPlayRef.current = { id: item.id, variant, seq };
    try {
      const playback = await requestPlayback(item.id, positionMs, variant, { resumeVariant: true });
      if (!acceptPlayback(item, variant, seq)) return;
      finishedWatchRef.current = null;
      setPlaying({
        item: syncPlaybackDuration(item, variant, playback),
        playback,
        variant,
        startPaused,
        playbackId: nextPlaybackSessionId(),
        skipNotice: null,
        retainNotice: null,
      });
      await mediaStopVariant(item.id, previousVariant).catch(() => undefined);
    } catch (err) {
      if (seq === playSeqRef.current) {
        retainCurrentPlayback(seq);
        notify.error(err, t("media.playFailed"));
      }
    } finally {
      if (seq === playSeqRef.current) setPlayBusy(null);
    }
  };

  const revealSource = async (item: MediaItem) => {
    try {
      await mediaRevealSource(item.id);
    } catch (err) {
      notify.error(err);
    }
  };

  const revealRecording = (item: MediaItem) => {
    if (item.hasFile) return mediaReveal(item.id).catch((err) => notify.error(err));
    if (item.hasSource) return revealSource(item);
    if (item.hasBurn && item.burnPath) {
      return mediaRevealFile(item.id, item.burnPath).catch((err) => notify.error(err));
    }
    notify.error(t("media.missing"));
  };

  const clipLabel = (item: MediaItem, preferred?: PlaybackVariant) => {
    const label = t("media.clipIndex", { n: item.clipIndex + 1 });
    const variant = manualReplayVariant(item, preferred);
    return !item.hasFile && variant ? label + " · " + t(replayActionKey(variant)) : label;
  };

  // 自然播完后由 handleClipFinished 调用一次明确的同场自动切段请求；
  // 请求校验完整分组和最新操作后，再交给 switchClip 在提交前复核并替换画面。
  autoNextRequestRef.current = () => {
    const gate = autoNextGateRef.current;
    if (!gate) return;
    void requestSameGroupAutoNext<MediaItem>({
      gate,
      isEnabled: () => autoPlayRef.current,
      getCurrent: () => {
        const current = playingRef.current;
        if (!current) return null;
        return {
          playbackId: current.playbackId,
          itemId: current.item.id,
          variant: current.variant,
          version: autoNextClipVersion(current.item),
          item: current.item,
        } satisfies AutoNextCurrent<MediaItem>;
      },
      getFinished: (playbackId) => {
        const finished = finishedWatchRef.current;
        return finished && finished.playbackId === playbackId ? finished : null;
      },
      loadGroup: (groupId) => mediaGroupClips(groupId),
      onGroupLoaded: (groupId, clips) => {
        if (!mountedRef.current) return;
        const live = playingRef.current;
        if (!live || (live.item.groupId || live.item.id) !== groupId) return;
        const fresh = { id: groupId, clips: sortAutoNextClips(clips) };
        theaterGroupRef.current = fresh;
        setTheaterGroup(fresh);
      },
      openNext: (next, context) => {
        const nextId = next.id;
        const expectedVersion = context.nextVersion;
        const stillSameNext = () => {
          const group = theaterGroupRef.current;
          if (!group || group.id !== context.token.groupId) return false;
          const liveNext = group.clips.find((clip) => clip.id === nextId);
          return Boolean(liveNext && autoNextClipVersion(liveNext) === expectedVersion);
        };
        return switchClip(next, {
          allowOverlap: true,
          autoNext: {
            ...context,
            isActive: () => context.isActive() && stillSameNext(),
          },
        });
      },
      onNotice: (notice) => {
        if (mountedRef.current) setAutoNextNotice(notice);
      },
    });
  };

  const changeAutoPlayPreference = (next: boolean) => {
    if (!onAutoPlaySameGroupChange || autoPlaySaving || next === autoPlayRef.current) return;
    autoPlayRef.current = next;
    if (!next) invalidateAutoNext();
    setAutoPlaySaving(true);
    void Promise.resolve()
      .then(() => onAutoPlaySameGroupChange(next))
      .catch((err) => {
        if (mountedRef.current) notify.error(err);
      })
      .finally(() => {
        if (mountedRef.current) setAutoPlaySaving(false);
      });
  };

  const revealFile = async (file: MediaFile) => {
    try {
      await mediaRevealFile(file.sessionId, file.path);
    } catch (err) {
      notify.error(err);
    }
  };

  // 拖到当前窗口外：后端换一个窗口重开，播放器从新窗口的偏移起播，保留暂停态。
  const seekTo = async (
    item: MediaItem,
    positionMs: number,
    options?: { startPaused?: boolean },
  ) => {
    if (theaterWriteRef.current) return;
    invalidateAutoNext();
    const seq = ++playSeqRef.current;
    const current = playingRef.current;
    setPlayBusy(null);
    // 跨窗手拖/从头重看都会打断上一次“已看完”资格；同片跨窗续播沿用 playbackId 与提示。
    finishedWatchRef.current = null;
    try {
      const variant = current?.variant ?? "main";
      const startPaused = options?.startPaused ?? !videoPlayingRef.current;
      const sameSession = current?.item.id === item.id && current.variant === variant;
      const playbackId = sameSession ? current.playbackId : nextPlaybackSessionId();
      desiredPlayRef.current = { id: item.id, variant, seq };
      // IPC 的 positionMs 是 i64；播放器上报的是毫秒浮点数，直接传会被拒绝。
      const playback = await requestPlayback(item.id, Math.round(positionMs), variant);
      if (!acceptPlayback(item, variant, seq)) return;
      const syncedItem = syncPlaybackDuration(item, variant, playback);
      setPlayPosition(playback.startMs + playback.offsetMs);
      // 跨窗 seek 到新窗口起点（如 0ms）时新窗口可能不触发 onSeeked，
      // 必须在提交时立刻推进 seekRevision，让弹幕清屏并重建游标。
      setSeekRevision((value) => value + 1);
      setPlaying((prev) => {
        const keepSession = Boolean(prev && prev.item.id === item.id && prev.variant === variant);
        return {
          item: syncedItem,
          playback,
          variant,
          startPaused,
          playbackId: keepSession && prev ? prev.playbackId : playbackId,
          skipNotice: keepSession && prev && positionMs > 1 ? prev.skipNotice : null,
          retainNotice: keepSession && prev && positionMs > 1 ? prev.retainNotice : null,
        };
      });
    } catch (err) {
      if (seq === playSeqRef.current) notify.error(err, t("media.playFailed"));
    }
  };

  const jumpToChat = async (id: string, ms: number) => {
    const current = playingRef.current;
    if (!current || theaterWriteRef.current || playbackSuspended) return;
    const startPaused = replayControls.current?.paused() ?? !videoPlayingRef.current;
    invalidateAutoNext();
    finishedWatchRef.current = null;
    if (id === current.item.id) {
      if (replayTarget(ms, playingDurationMs) === null) {
        notify.error(t("media.chat.unavailable"));
        return;
      }
      // 同片已有后端请求在途时，最后一次定位也交给后端，防止旧请求换掉本地播放窗口。
      if (!playRequestsRef.current.size && replayControls.current?.seekLocal(ms)) {
        const seq = ++playSeqRef.current;
        desiredPlayRef.current = { id, variant: current.variant, seq };
        setPlayBusy(null);
        return;
      }
      await seekTo(current.item, ms, { startPaused });
      return;
    }
    let clip = playGroup?.clips.find((entry) => entry.id === id);
    if (!clip) {
      const seq = ++playSeqRef.current;
      desiredPlayRef.current = { id, variant: current.variant, seq };
      const groupId = current.item.groupId || current.item.id;
      const clips = await mediaGroupClips(groupId).catch(() => []);
      if (seq !== playSeqRef.current || !mountedRef.current) return;
      clip = clips.find((entry) => entry.id === id);
      retainCurrentPlayback(seq);
      if (clip) setTheaterGroup({ id: groupId, clips });
    }
    // 跨段的目标版本可能比主文件长。先校验时间格式，打开后按实测时长复查。
    if (!clip || !manualReplayVariant(clip, current.variant) || replayTarget(ms, 0) === null) {
      notify.error(t("media.chat.unavailable"));
      return;
    }
    await switchClip(clip, { jump: { positionMs: ms, startPaused } });
  };

  const replaySkippedFromStart = async () => {
    const current = playingRef.current;
    if (!current || theaterWriteRef.current) return;
    followReplayChat();
    await seekTo(current.item, 0, { startPaused: false });
  };

  /** 再次烧录时如果正在看旧烧录版，需要停旧 HLS 并按当前位置打开新产物。 */
  const reloadBurnAfterBurn = async (item: MediaItem, positionMs: number) => {
    if (!mountedRef.current) return false;
    invalidateAutoNext();
    const seq = ++playSeqRef.current;
    desiredPlayRef.current = { id: item.id, variant: "burn", seq };
    try {
      const startPaused = replayControls.current?.paused() ?? !videoPlayingRef.current;
      // local.open 对同一 session + 同一窗口会复用旧转封装，必须先停。
      await stopPlayback(item.id);
      if (!mountedRef.current) return false;
      const playback = await requestPlayback(item.id, Math.round(positionMs), "burn", { resumeVariant: true });
      if (!acceptPlayback(item, "burn", seq)) return true;
      finishedWatchRef.current = null;
      setPlaying((prev) => ({
        item: prev && prev.item.id === item.id ? { ...prev.item, ...item } : item,
        playback,
        variant: "burn",
        startPaused,
        playbackId: nextPlaybackSessionId(),
        skipNotice: null,
        retainNotice: null,
      }));
      return true;
    } catch (err) {
      if (mountedRef.current && playSeqRef.current === seq) {
        notify.error(err, t("media.playFailed"));
      }
      return false;
    }
  };

  const focusChatOnOpen = useRef(false);
  useLayoutEffect(() => {
    if (chatOpen && focusChatOnOpen.current) chatHandle.current?.focus();
    focusChatOnOpen.current = false;
  }, [chatOpen, playingGroupId]);

  // 先处理子浮层和搜索，再退出全屏、回放剧院、房间页。
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (layerHandlesKey(event, theaterRef.current)) return;
      if (removalRef.current || burnDialogOpen || event.isComposing || event.keyCode === 229) return;
      if (playingRef.current && (event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "f") {
        event.preventDefault();
        setChat(true);
        if (chatOpen) chatHandle.current?.focus();
        else focusChatOnOpen.current = true;
        return;
      }
      if (playingRef.current && event.key === "F11" && workspace.current) {
        event.preventDefault();
        if (!event.repeat) void workspace.current.toggle();
        return;
      }
      if (event.key !== "Escape" || event.repeat) return;
      if (playingRef.current) {
        event.preventDefault();
        if (chatOpen && chatHandle.current?.clear()) return;
        if (fullscreenRef.current) {
          void workspace.current?.toggle();
          return;
        }
        void closePlay();
        return;
      }
      onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hostId, burnDialogOpen, chatOpen, closePlay]);

  const refreshView = async () => {
    if (refreshing || loading) return;
    setRefreshing(true);
    try {
      // 手动刷新必须非静默：让按钮进入 loading 并在失败时提示错误；
      // hasLoaded 为 true 时网格不会被骨架屏替换，同时保留分页与分组展开态。
      if (await loadFiles(0, { silent: false, keepDepth: true })) {
        notify.success(t("media.refreshed"));
      }
    } finally {
      setRefreshing(false);
    }
  };

  const openBurn = (item: MediaItem) => {
    if (burnSettings && !burnSettings.burnConfirm) {
      if (busy !== null || burnPreflightRef.current) return;
      burnPreflightRef.current = true;
      setBurnPreflighting(true);
      const options = burnOptionsFromSettings(burnSettings);
      // 跳过确认弹窗也必须先预检；否则纯音频/缺 libass/磁盘不足会直接写
      // burn_state=failed，在媒体库留下永远重试不成功的失败卡。
      void sessionBurnPreflight(item.id, options)
        .then((preflight) => {
          burnPreflightRef.current = false;
          if (!mountedRef.current) return;
          setBurnPreflighting(false);
          if (preflight.blockedCode) {
            const key = burnBlockKey(preflight.blockedCode) ?? "burn.blockGeneric";
            const base = t(key);
            notify.error(
              preflight.blockedDetail
                ? t("burn.withDetail", { message: base, detail: sanitizeDisplayText(preflight.blockedDetail) })
                : base,
            );
            return;
          }
          void postOne("burn", item, options);
        })
        .catch((err) => {
          burnPreflightRef.current = false;
          if (!mountedRef.current) return;
          setBurnPreflighting(false);
          notify.error(err);
        });
      return;
    }
    setBurnItem(item);
    setBurnDialogOpen(true);
  };

  // 写操作仍须获得场次写锁。只释放本剧院当前持有的那个回放版本。
  const withPlaybackReleased = async <T,>(
    item: MediaItem,
    operation: () => Promise<T>,
    deletingSource = false,
  ): Promise<T> => {
    const current = playingRef.current;
    if (current?.item.id !== item.id) return operation();

    invalidateAutoNext();
    const position = Math.round(playPositionRef.current);
    // waiting 也会冻结弹幕，但只有用户暂停才应在写操作后保持暂停。
    const startPaused = replayControls.current?.paused() ?? !videoPlayingRef.current;
    const seq = ++playSeqRef.current;
    theaterWriteRef.current = true;
    setPlaybackSuspended(true);
    let stopped = false;
    let succeeded = false;
    try {
      // 已发送的 seek 可能还没在后端打开新窗口。等它返回，再释放读锁。
      await Promise.allSettled(playRequestsRef.current);
      await mediaStopVariant(item.id, current.variant);
      stopped = true;
      const result = await operation();
      succeeded = true;
      return result;
    } finally {
      try {
        if (stopped && mountedRef.current && playSeqRef.current === seq) {
          const clips = await mediaGroupClips(item.groupId || item.id).catch(() => []);
          if (mountedRef.current && playSeqRef.current === seq) {
            const fresh = clips.find((clip) => clip.id === item.id) ?? item;
            const variant = current.variant === "source" && (!fresh.hasSource || (deletingSource && succeeded))
              ? "main"
              : current.variant;
            desiredPlayRef.current = { id: fresh.id, variant, seq };
            const playback = await requestPlayback(fresh.id, position, variant, { resumeVariant: true });
            if (acceptPlayback(fresh, variant, seq)) {
              finishedWatchRef.current = null;
              setPlaying({
                item: syncPlaybackDuration(fresh, variant, playback),
                playback,
                variant,
                startPaused,
                playbackId: nextPlaybackSessionId(),
                skipNotice: null,
                retainNotice: null,
              });
            }
          }
        }
      } catch (err) {
        if (mountedRef.current && playSeqRef.current === seq) {
          desiredPlayRef.current = null;
          setPlaying(null);
          notify.error(err, t("media.playFailed"));
        }
      } finally {
        theaterWriteRef.current = false;
        if (mountedRef.current) setPlaybackSuspended(false);
      }
    }
  };

  /** 烧录成功只更新独立派生字段，不改变主文件/后处理状态。 */
  const applyBurnSuccess = async (item: MediaItem, result: PostResult) => {
    if (!mountedRef.current) return;
    const burnPatch = {
      burnPath: result.path,
      burnState: "done" as const,
      burnError: null,
      hasBurn: true,
    };
    const current = playingRef.current;
    const resumeAt = playPositionRef.current;
    setItems((prev) => prev.map((entry) => (entry.id === item.id ? { ...entry, ...burnPatch } : entry)));
    setPlaying((prev) =>
      prev && prev.item.id === item.id ? { ...prev, item: { ...prev.item, ...burnPatch } } : prev,
    );
    // 只有正在看旧烧录版时才需要重新打开新产物；主文件/源封装保持当前画面。
    if (mountedRef.current && current && current.item.id === item.id && current.variant === "burn") {
      const merged: MediaItem = { ...current.item, ...burnPatch };
      if (!(await reloadBurnAfterBurn(merged, resumeAt)) && mountedRef.current) {
        await closePlay();
      }
    }
    if (mountedRef.current) {
      const burnSpec = mediaSpecLabel(
        mergeOutputSpecInput({
          videoWidth: result.videoWidth,
          videoHeight: result.videoHeight,
          mixedDimensions: null,
        }),
      );
      notify.success(t("media.burnCreated", { size: formatSize(result.size) }), burnSpec);
    }
  };

  // 抽屉里的单条后处理：只作用于当前正在回放的这条。
  const postOne = async (
    kind: "remux" | "ass" | "burn",
    item: MediaItem,
    burnOptions?: BurnOptions,
  ) => {
    if (busy || theaterWriteRef.current || (kind === "remux" && playBusy)) return;
    setBusy(kind);
    try {
      if (kind === "remux") {
        const result = await withPlaybackReleased(item, () => sessionRemux(item.id));
        const remuxSpec = mediaSpecLabel(postResultSpecInput(item, result));
        notify.success(t("media.remuxOne", { size: formatSize(result.size) }), remuxSpec);
      } else if (kind === "burn") {
        const result = await sessionBurnDanmaku(item.id, burnOptions);
        await applyBurnSuccess(item, result);
      } else {
        const result = await sessionExportDanmaku(item.id);
        notify.success(t("media.exportOne", { path: result.path }));
      }
      await loadFiles(0, { silent: true, keepDepth: true });
    } catch (err) {
      notify.error(
        formatTaskActionError(
          err,
          {
            action: "open_task",
            retryAllowed: false,
            taskKind: kind === "ass" ? "danmaku" : kind === "burn" ? "burn" : "post",
            postMode: kind === "remux" ? "convert" : item.postMode,
            surface: "media",
          },
          (key, params) => (params ? t(key, params) : t(key)),
          i18n.resolvedLanguage ?? i18n.language,
        ),
        t(kind === "ass" ? "media.exportAssFailed" : "media.postFailed"),
      );
      await loadFiles(0, { silent: true, keepDepth: true });
    } finally {
      setBusy(null);
    }
  };

  // 后处理失败/取消后重试；后端会用当前设置重新跑，并把结果写回这条录像。
  const retryOne = async (item: MediaItem) => {
    if (busy || theaterWriteRef.current || playBusy) return;
    setBusy("retry:" + item.id);
    try {
      const result = await withPlaybackReleased(item, () => postRetry(item.id));
      const retrySpec = mediaSpecLabel(postResultSpecInput(item, result));
      notify.success(t("media.retryDone", { size: formatSize(result.size) }), retrySpec);
      await loadFiles(0, { silent: true, keepDepth: true });
    } catch (err) {
      notify.error(
        formatTaskActionError(
          err,
          {
            action: "open_task",
            retryAllowed: false,
            taskKind: "post",
            postMode: item.postMode,
            surface: "media",
          },
          (key, params) => (params ? t(key, params) : t(key)),
          i18n.resolvedLanguage ?? i18n.language,
        ),
        t("media.postFailed"),
      );
      await loadFiles(0, { silent: true, keepDepth: true });
    } finally {
      setBusy(null);
    }
  };

  // 烧录失败/取消后单独重试，不影响主文件后处理。
  const burnRetryOne = async (item: MediaItem) => {
    if (busy) return;
    setBusy("burn-retry:" + item.id);
    try {
      const result = await sessionBurnRetry(item.id);
      await applyBurnSuccess(item, result);
      await loadFiles(0, { silent: true, keepDepth: true });
    } catch (err) {
      notify.error(
        formatTaskActionError(
          err,
          {
            action: "open_task",
            retryAllowed: false,
            taskKind: "burn",
            surface: "media",
          },
          (key, params) => (params ? t(key, params) : t(key)),
          i18n.resolvedLanguage ?? i18n.language,
        ),
        t("media.burnFailed"),
      );
      await loadFiles(0, { silent: true, keepDepth: true });
    } finally {
      setBusy(null);
    }
  };

  const cancelOne = async (item: MediaItem) => {
    try {
      const count = await postCancel(item.id);
      notify.info(count > 0 ? t("media.cancelRequested") : t("media.cancelIdle"));
    } catch (err) {
      notify.error(err);
    }
  };

  // 只删源封装：后端会先 ffprobe 校验主文件，失败时不会动源文件。
  const deleteSource = async (item: MediaItem) => {
    if (busy || theaterWriteRef.current || playBusy) return;
    setBusy("delete-source:" + item.id);
    try {
      const outcome = await withPlaybackReleased(item, () => mediaDeleteSource(item.id), true);
      if (outcome === "moved") notify.success(t("media.sourceDeleteDone"));
      else notify.warning(t("media.sourceAlreadyMissing"));
      await loadFiles(0, { silent: true, keepDepth: true });
    } catch (err) {
      notify.error(err);
    } finally {
      setBusy(null);
    }
  };

  const confirmRemoval = async (request: RemovalRequest) => {
    if (removalRef.current !== request || busy || playBusy || theaterWriteRef.current) return;
    changeRemoval(null);
    const { item, kind } = request;
    const current = playingRef.current;
    if (item.roomId !== hostId) return;
    if (kind === "forget") {
      if (current) return;
    } else {
      if (!infoOpen || current?.playbackId !== request.playbackId) return;
      if (kind === "source") {
        if (canDeleteSource) await deleteSource(item);
        return;
      }
    }
    setBusy(item.id);
    try {
      const groupId = item.groupId || item.id;
      if (kind === "permanent") await closePlay();
      const count = await mediaDeleteGroup(groupId, request.ids, kind);
      expandedGroupIdsRef.current.delete(groupId);
      forgetSummary(groupId);
      setMergeConfirm((prev) => (prev?.groupId === groupId ? null : prev));
      notify.success(t(kind === "forget" ? "media.forgotten" : "media.deletedBatch", { n: count }));
      await loadFiles(0, { silent: true, keepDepth: true });
    } catch (err) {
      notify.error(err);
      // 整场删除是逐段进行的：某一段失败时前面可能已经删掉，重拉一次避免列表残留。
      await loadFiles(0, { silent: true, keepDepth: true });
    } finally {
      setBusy(null);
    }
  };

  // 补齐全组并按实际片序排序后预检：列表按片段分页，不能只拿当前页的几段去合并。
  const prepareMerge = async (groupId: string) => {
    const fetched = await mediaGroupClips(groupId);
    const ordered = [...fetched].sort(
      (a, b) => a.clipIndex - b.clipIndex || a.startedAt - b.startedAt,
    );
    const blocked = mergeBlockReason(ordered);
    if (blocked) return { blocked };
    const sessionIds = ordered.map((clip) => clip.id);
    const preview = await mergePreview(sessionIds);
    return { blocked: null, sessionIds, preview, clips: ordered };
  };

  // 真正调用合并：去重说明属于主结果，弹幕/字幕警告仍单独归类，避免去重提示被误报成弹幕失败。
  const executeMerge = async (groupId: string, sessionIds: string[], token?: string) => {
    const result = await sessionsMerge(sessionIds, token);
    if (!mountedRef.current) return;
    const size = formatSize(result.size);
    const base = result.shortfallMs != null
      ? t("media.mergeDoneShort", {
          size,
          seconds: Math.max(1, Math.round(result.shortfallMs / 1000)),
        })
      : t("media.mergeDone", { size });
    // 输出规格、去重说明与独立原始弹幕副本等提示都由后端结果决定，前端不自行拼接业务结论。
    const outputSpec = mediaSpecLabel(mergeOutputSpecInput(result));
    const { text, warning } = mergeNotice(base, result, outputSpec);
    if (warning) {
      notify.warning(text + " · " + t("media.mergeChatWarning"), warning);
    } else {
      notify.success(text);
    }
    expandedGroupIdsRef.current.delete(groupId);
    forgetSummary(groupId);
    await loadFiles(0, { silent: true, keepDepth: true });
  };

  // 合并本场：预检返回 transcode 才弹确认框；无损路径直接合并。
  const mergeGroup = async (group: MediaGroup) => {
    if (busy || mergeSubmitting) return;
    const seq = ++mergeSeqRef.current;
    setBusy("merge:" + group.id);
    try {
      const plan = await prepareMerge(group.id);
      if (seq !== mergeSeqRef.current || !mountedRef.current) return;
      if (plan.blocked !== null) {
        notify.error(t(plan.blocked), t("media.mergeFailed"));
        return;
      }
      if (plan.preview.transcode) {
        setMergeConfirm({
          groupId: group.id,
          sessionIds: plan.sessionIds,
          preview: plan.preview,
          clips: plan.clips,
          failed: false,
        });
        return;
      }
      await executeMerge(group.id, plan.sessionIds, plan.preview.token);
    } catch (err) {
      const notice = mergeFailureNotice(err);
      if (notice.level === "info") {
        notify.info(t(notice.titleKey));
      } else if (seq === mergeSeqRef.current && mountedRef.current) {
        notify.error(err, t(notice.titleKey));
      }
    } finally {
      setBusy((current) => (current === "merge:" + group.id ? null : current));
    }
  };

  // 确认前取消不生成成片，提交后可收起弹窗并在任务中心取消。
  const cancelMergeConfirm = () => {
    setMergeConfirm(null);
  };

  // 用户确认转码：携带预检 token 执行；失败时保留确认框，原片未改，可重试或取消。
  const confirmMerge = async () => {
    const pending = mergeConfirm;
    if (!pending || mergeSubmitting || busy) return;
    setMergeSubmitting(true);
    setMergeConfirm((prev) => (prev ? { ...prev, failed: false } : prev));
    setBusy("merge:" + pending.groupId);
    try {
      await executeMerge(pending.groupId, pending.sessionIds, pending.preview.token);
      if (mountedRef.current) setMergeConfirm(null);
    } catch (err) {
      const notice = mergeFailureNotice(err);
      if (notice.level === "info") {
        notify.info(t(notice.titleKey));
        if (mountedRef.current) setMergeConfirm(null);
      } else {
        if (!mountedRef.current) return;
        setMergeConfirm((prev) => (prev ? { ...prev, failed: true } : prev));
        notify.error(err, t(notice.titleKey));
      }
    } finally {
      setMergeSubmitting(false);
      setBusy((current) => (current === "merge:" + pending.groupId ? null : current));
    }
  };

  // 失败后重试：重新补齐全组并预检，不复用可能已失效的 token；规格变化时留在确认框再次确认。
  const retryMerge = async () => {
    const pending = mergeConfirm;
    if (!pending || mergeSubmitting || busy) return;
    const seq = ++mergeSeqRef.current;
    setMergeSubmitting(true);
    setMergeConfirm((prev) => (prev ? { ...prev, failed: false } : prev));
    setBusy("merge:" + pending.groupId);
    try {
      const plan = await prepareMerge(pending.groupId);
      if (seq !== mergeSeqRef.current || !mountedRef.current) return;
      if (plan.blocked !== null) {
        setMergeConfirm((prev) => (prev ? { ...prev, failed: true } : prev));
        notify.error(t(plan.blocked), t("media.mergeFailed"));
        return;
      }
      const samePlan = plan.preview.token === pending.preview.token;
      if (plan.preview.transcode && !samePlan) {
        setMergeConfirm({
          groupId: pending.groupId,
          sessionIds: plan.sessionIds,
          preview: plan.preview,
          clips: plan.clips,
          failed: false,
        });
        return;
      }
      await executeMerge(pending.groupId, plan.sessionIds, plan.preview.token);
      if (mountedRef.current) setMergeConfirm(null);
    } catch (err) {
      const notice = mergeFailureNotice(err);
      if (notice.level === "info") {
        notify.info(t(notice.titleKey));
        if (mountedRef.current && seq === mergeSeqRef.current) setMergeConfirm(null);
        return;
      }
      if (seq !== mergeSeqRef.current || !mountedRef.current) return;
      setMergeConfirm((prev) => (prev ? { ...prev, failed: true } : prev));
      notify.error(err, t(notice.titleKey));
    } finally {
      setMergeSubmitting(false);
      setBusy((current) => (current === "merge:" + pending.groupId ? null : current));
    }
  };

  const fileFiltersActive = keyword !== "" || range !== 0 || onlyDanmaku;

  const rangeItems: Array<{ key: Range; label: string }> = [
    { key: 0, label: t("media.rangeAll") },
    { key: 1, label: t("media.rangeToday") },
    { key: 7, label: t("media.range7") },
    { key: 30, label: t("media.range30") },
  ];

  const removalKeys = removal && (
    removal.kind === "permanent" && !supportsChat
      ? (["media.deleteAllTitle", "media.deleteAllBodyNoChat", "media.confirmDeleteAll"] as const)
      : removalCopy[removal.kind]
  );
  const statusLine = busy || burnPreflighting ? t("common.loading") : null;

  return (
    <PageShell>
      <PageHeader
        leading={
          <button
            type="button"
            onClick={onClose}
            className="focus-ring -ml-1 inline-flex w-fit items-center gap-1 rounded-badge px-1 py-0.5 text-caption text-muted transition-colors hover:text-ink"
          >
            <IconBack />
            {t("media.backToMonitor")}
          </button>
        }
        prefix={
          <PlatformPreview
            platform={room.platform}
            url={room.avatarUrl}
            kind="avatar"
            className="h-9 w-9 rounded-panel border border-line"
            fallback={
              <span
                className="grid h-full w-full place-items-center text-strong font-semibold text-white/90"
                style={{ background: PLATFORM_TINT[room.platform] ?? "#3a3f47" }}
              >
                {(room.hostName || room.roomKey).slice(0, 1).toUpperCase()}
              </span>
            }
          />
        }
        title={room.hostName || room.roomKey}
        subtitle={
          <span className="flex flex-wrap items-center gap-x-3 gap-y-1">
            <span className="shrink-0">{t("platformName." + room.platform, { defaultValue: room.platform })}</span>
            <span className="truncate">{room.title || room.canonicalUrl}</span>
            <span className="font-mono tabular-nums">{room.roomKey}</span>
          </span>
        }
        actions={
          <Button
            size="lg"
            variant="secondary"
            loading={loading || refreshing}
            loadingLabel={t("media.refreshing")}
            disabled={loading || refreshing}
            onClick={() => void refreshView()}
          >
            {t("common.refresh")}
          </Button>
        }
      />

      <PageToolbar>
        <PageSearch
          value={query}
          onChange={setQuery}
          placeholder={t("media.roomSearch")}
          clearLabel={t("common.clear")}
        />
        <Segmented
          value={String(range)}
          onChange={(next) => setRange(Number(next) as Range)}
          items={rangeItems.map((one) => ({ key: String(one.key), label: one.label }))}
        />
        {supportsChat && <FilterChip active={onlyDanmaku} onClick={() => setOnlyDanmaku((on) => !on)}>
          {t("media.onlyDanmaku")}
        </FilterChip>}
        <SelectMenu
          size="md"
          value={sort}
          onChange={(next) => setSort(next as SortKey)}
          options={[
            { value: "recent", label: t("media.sortRecent") },
            { value: "duration", label: t("media.sortDuration") },
            { value: "size", label: t("media.sortSize") },
          ]}
          ariaLabel={t("media.sortLabel")}
          className="ml-auto w-[140px] justify-between"
        />
      </PageToolbar>
      {statusLine ? (
        <div className="mx-5 mb-2 flex items-center justify-between rounded-ctl border border-line bg-raised px-3 py-2 text-caption text-ink-soft">
          <span className="truncate">{statusLine}</span>
        </div>
      ) : null}

      <PageBody className="pb-5">
      {loading && !hasLoaded ? (
          showSkeleton ? (
            <div className="grid gap-3" style={GRID_STYLE} role="status" aria-live="polite">
              <span className="sr-only">{t("common.loading")}</span>
              {[0, 1, 2, 3, 4, 5].map((card) => (
                <div key={card} className="overflow-hidden rounded-panel border border-line bg-surface">
                  <div className="aspect-video animate-pulse bg-raised motion-reduce:animate-none" />
                  <div className="space-y-2 px-3 py-2.5">
                    <div className="h-3 w-4/5 animate-pulse rounded bg-raised motion-reduce:animate-none" />
                    <div className="h-2.5 w-3/5 animate-pulse rounded bg-raised/70 motion-reduce:animate-none" />
                  </div>
                </div>
              ))}
            </div>
          ) : null
        ) : items.length === 0 ? (
          <PageEmpty
            className="flex-1"
            title={fileFiltersActive ? t("media.noMatchTitle") : t("media.emptyTitle")}
            description={fileFiltersActive ? t("media.noMatchBody") : t("media.emptyBody")}
            icon={<EmptyArt kind={keyword.trim() ? "search" : fileFiltersActive ? "filter" : "media"} />}
          />
        ) : (
          <div className="grid gap-3" style={GRID_STYLE}>
            {groups.map((group) => {
              const item = group.primary;
              // 封面优先播放第一个真的有文件的片段：首片段被单独删掉/文件丢失时，
              // 后面仍在的片段不能因为 primary 不可播而整组都点不开。
              const playable = group.clips.find((clip) => manualReplayVariant(clip));
              const coverVariant = playable && manualReplayVariant(playable);
              const coverLabel = t(replayActionKey(coverVariant));
              const sourceStatus = sourceStatusKey(item);
              // 分段场次里首片段的缩略图可能还没生成；封面取第一个有图的片段，避免整组一直显示占位。
              const cover = group.clips.find((clip) => clip.thumbnailUrl)?.thumbnailUrl ?? item.thumbnailUrl;
              const isPlaying = group.clips.some((clip) => clip.id === playing?.item.id);
              const isBusy = group.clips.some((clip) => clip.id === playBusy);
              const jobClip = group.clips.find((clip) => {
                const state = postJobs[clip.id]?.state;
                return state === "queued" || state === "running";
              });
              const job = jobClip && postJobs[jobClip.id];
              const retryClip = group.clips.find(
                (clip) => clip.postState === "failed" || clip.postState === "cancelled",
              );
              const burnRetryClip = group.clips.find(
                (clip) => hasOriginalVideo(clip) && (clip.burnState === "failed" || clip.burnState === "cancelled"),
              );
              const retryable = Boolean(retryClip);
              const burnRetryable = Boolean(burnRetryClip);
              const groupHasBurn = group.clips.some((clip) => clip.hasBurn);
              const missingClips = Math.max(0, group.clipCount - group.clips.length);
              const missingState = !job && missingRecordingState(group.clips, group.clipCount);
              const summaryState = clipSummaries[group.id];
              const groupSpecLabel = mediaSpecLabel(groupSpecInput(group));
              return (
                <article
                  key={group.id}
                  className={cx(
                    "group flex flex-col overflow-hidden rounded-panel border bg-surface transition-colors duration-150",
                    "border-line hover:border-line-strong",
                  )}
                >
                  <div className="relative aspect-video w-full overflow-hidden bg-raised">
                    {missingState ? (
                      <div className="flex h-full flex-col items-center justify-center gap-2 text-caption text-muted">
                        <FileQuestion size={24} strokeWidth={1.5} aria-hidden />
                        {t(missingState === "missing" ? "media.missing" : "media.visibleClipsMissing")}
                      </div>
                    ) : cover ? (
                      <img
                        src={cover}
                        loading="lazy"
                        decoding="async"
                        alt=""
                        draggable={false}
                        className="h-full w-full object-cover transition-transform duration-300 group-hover:scale-[1.02]"
                      />
                    ) : (
                      <div className="flex h-full w-full items-center justify-center text-caption text-faint">
                        {coverVariant === "main" || !playable ? t("media.thumbsPending") : coverLabel}
                      </div>
                    )}

                    <button
                      type="button"
                      onClick={(event) => {
                        if (playable && coverVariant) void openPlay(playable, coverVariant, event.currentTarget);
                      }}
                      disabled={!coverVariant}
                      title={coverVariant && coverVariant !== "main" ? coverLabel : undefined}
                      aria-label={coverLabel}
                      className="focus-ring absolute inset-0 flex items-center justify-center disabled:cursor-not-allowed"
                    >
                      <span className={cx(
                        "h-10 w-10 items-center justify-center rounded-full bg-black/55 text-white opacity-0 backdrop-blur-[2px] transition-opacity duration-150 group-hover:opacity-100",
                        coverVariant ? "flex" : "hidden",
                      )}>
                        {isBusy ? (
                          <span className="h-3.5 w-3.5 animate-spin rounded-full border-[1.5px] border-white/40 border-t-white" />
                        ) : (
                          <IconPlay />
                        )}
                      </span>
                    </button>

                    {!missingState ? (
                      <div className="pointer-events-none absolute left-2 top-2 z-10 flex max-w-[calc(100%-1rem)] flex-col items-start gap-1">
                        {!job && !burnRetryable && !retryable ? (
                          <span className={cx(MEDIA_CORNER_BADGE, "max-w-full truncate text-meta text-white/95")}>
                            {item.postMode === "convert"
                              ? t("media.postConverted")
                              : item.postMode === "custom"
                                ? t("media.postCustom")
                                : t("media.postSource")}
                            {groupHasBurn ? " · " + t("media.hasBurn") : ""}
                            {item.sourceDeleted ? " · " + t("media.sourceDeleted") : ""}
                          </span>
                        ) : null}

                        {job && jobClip ? (
                          <button
                            type="button"
                            onClick={() => void cancelOne(jobClip)}
                            className={cx(MEDIA_CORNER_BADGE_BUTTON, "max-w-full truncate text-meta text-white/90")}
                          >
                            {job.stage === "queued"
                              ? t("media.postQueued")
                              : job.percent + "% · " + t("media.cancelPost")}
                          </button>
                        ) : (
                          <>
                            {burnRetryable ? (() => {
                              const lang = i18n.resolvedLanguage ?? i18n.language;
                              const tr = (key: string, params?: Record<string, string>) =>
                                params ? t(key, params) : t(key);
                              const burnFailureTitle =
                                burnRetryClip?.burnState === "cancelled"
                                  ? t("media.burnCancelledRetryHint")
                                  : formatTaskFailureDisplay(
                                      burnRetryClip?.burnError
                                        ? localizeTaskMessage(burnRetryClip.burnError, tr, lang) ?? burnRetryClip.burnError
                                        : null,
                                      { action: "retry_burn", retryAllowed: true, taskKind: "burn", hasRun: false, surface: "media" },
                                      tr,
                                      lang,
                                    ).fullText;
                              return (
                                <button
                                  type="button"
                                  onClick={() => burnRetryClip && void burnRetryOne(burnRetryClip)}
                                  title={burnFailureTitle}
                                  className={cx(MEDIA_CORNER_BADGE_BUTTON, "max-w-full truncate text-micro text-player-warning")}
                                >
                                  {burnRetryClip?.burnState === "cancelled"
                                    ? t("media.burnCancelled")
                                    : t("media.burnFailed")}{" "}
                                  · {t("media.retryBurn")}
                                  {groupHasBurn ? " · " + t("media.hasBurn") : ""}
                                </button>
                              );
                            })() : null}
                            {retryable ? (() => {
                              const lang = i18n.resolvedLanguage ?? i18n.language;
                              const tr = (key: string, params?: Record<string, string>) =>
                                params ? t(key, params) : t(key);
                              const postFailureTitle =
                                retryClip?.postState === "cancelled"
                                  ? t("media.postCancelledRetryHint", { label: t("media.retry") })
                                  : formatTaskFailureDisplay(
                                      retryClip?.postError
                                        ? localizeTaskMessage(retryClip.postError, tr, lang) ?? retryClip.postError
                                        : null,
                                      {
                                        action: "retry_post",
                                        retryAllowed: true,
                                        retryLabel: t("media.retry"),
                                        taskKind: "post",
                                        postMode: retryClip?.postMode ?? null,
                                        hasRun: false,
                                        surface: "media",
                                      },
                                      tr,
                                      lang,
                                    ).fullText;
                              return (
                                <button
                                  type="button"
                                  onClick={() => retryClip && void retryOne(retryClip)}
                                  title={postFailureTitle}
                                  className={cx(MEDIA_CORNER_BADGE_BUTTON, "max-w-full truncate text-micro text-player-danger")}
                                >
                                  {retryClip?.postState === "cancelled"
                                    ? t("media.postCancelled")
                                    : t("media.postFailed")}{" "}
                                  · {t("media.retry")}
                                </button>
                              );
                            })() : null}
                          </>
                        )}
                      </div>
                    ) : null}

                    {!missingState ? (
                      <div className="pointer-events-none absolute inset-x-2 bottom-2 flex items-center justify-between gap-2">
                        <span className={cx(MEDIA_CORNER_BADGE, "shrink-0 font-mono text-meta tabular-nums text-white/95")}>
                          {formatDuration(group.durationMs)}
                        </span>
                        {group.danmakuCount > 0 ? (
                          <span className={cx(MEDIA_CORNER_BADGE, "min-w-0 truncate text-meta text-white/90")}>
                            {t("media.danmakuCount", { n: group.danmakuCount })}
                          </span>
                        ) : null}
                      </div>
                    ) : null}
                    {isPlaying ? (
                      <span className="pointer-events-none absolute inset-x-0 top-0 z-20 h-[2px] bg-accent" />
                    ) : null}
                  </div>

                  <div className="flex min-h-0 flex-1 flex-col gap-1 px-3 py-2.5">
                    <h3
                      className="line-clamp-2 text-body font-medium leading-[1.45] text-ink"
                      title={item.title || item.hostName || item.id}
                    >
                      {item.title || item.hostName || item.id}
                    </h3>
                    <p
                      className="min-w-0 break-words text-meta leading-4 text-muted"
                      title={groupSpecLabel}
                    >
                      {groupSpecLabel}
                    </p>
                    {missingState ? (
                      <p className="text-meta leading-4 text-muted">
                        {t(missingState === "missing" ? "media.restoreMissing" : "media.checkOtherClips")}
                      </p>
                    ) : null}
                    {missingState === "missing" ? (
                      <Button
                        size="sm"
                        variant="secondary"
                        disabled={busy !== null || playBusy !== null || refreshing || loading}
                        onClick={() => changeRemoval({ kind: "forget", item, ids: group.clips.map((clip) => clip.id) })}
                      >
                        {t("media.forget")}
                      </Button>
                    ) : null}
                    {coverVariant === "burn" ? (
                      <p className="text-meta leading-4 text-muted">{t("media.mainMissingBurn")}</p>
                    ) : null}
                    {item.sourcePath && item.sourcePath !== item.path ? (
                      <div className="mt-0.5 space-y-0.5 text-meta leading-4">
                        <div className="flex min-w-0 items-center gap-1">
                          <span className="shrink-0 text-faint">{t("media.mainFile")}</span>
                          <span className="truncate font-mono text-muted" title={item.path}>
                            {item.hasFile ? baseName(item.path) : t("media.fileMissing")}
                          </span>
                        </div>
                        <div className="flex min-w-0 items-center gap-1">
                          <span className="shrink-0 text-faint">{t("media.sourceFile")}</span>
                          {!sourceStatus ? (
                            <button
                              type="button"
                              onClick={() => void revealSource(item)}
                              title={item.sourcePath ?? undefined}
                              className="focus-ring truncate text-left font-mono text-accent-text hover:underline"
                            >
                              {baseName(item.sourcePath)}
                            </button>
                          ) : (
                            <span className="truncate text-faint">{t(sourceStatus)}</span>
                          )}
                        </div>
                      </div>
                    ) : null}
                    {group.clipCount > 1 ? (
                      <div className="flex flex-wrap items-center gap-1">
                        {group.clips.map((clip) => (
                          <button
                            key={clip.id}
                            type="button"
                            disabled={!manualReplayVariant(clip)}
                            onClick={(event) => {
                              const variant = manualReplayVariant(clip);
                              if (variant) void openPlay(clip, variant, event.currentTarget);
                            }}
                            aria-label={clipLabel(clip)}
                            title={`${clipLabel(clip)} · ${mediaSpecLabel(clipSpecInput(clip))}`}
                            className={cx(
                              "focus-ring rounded-badge border px-1.5 py-[1px] font-mono text-meta tabular-nums transition-colors disabled:cursor-not-allowed disabled:opacity-40",
                              playing?.item.id === clip.id
                                ? "border-accent bg-accent-soft text-accent-text"
                                : "border-line text-faint hover:border-line-strong hover:text-ink",
                            )}
                          >
                            {clip.clipIndex + 1}
                            {!clip.hasFile && manualReplayVariant(clip) ? " · " + t(clip.hasSource ? "media.sourceFile" : "media.burnVariant") : ""}
                          </button>
                        ))}
                        {missingClips > 0 && !filtered ? (
                          <button
                            type="button"
                            disabled={groupLoading === group.id}
                            onClick={() => void loadGroupClips(group)}
                            title={t("media.loadClips", { n: missingClips })}
                            className="focus-ring rounded-badge border border-dashed border-line px-1.5 py-[1px] font-mono text-meta text-faint transition-colors hover:border-line-strong hover:text-ink disabled:opacity-50"
                          >
                            {groupLoading === group.id ? "…" : "+" + missingClips}
                          </button>
                        ) : null}
                      </div>
                    ) : null}
                    {group.clipCount > 1 && summaryState ? (
                      <DedupHint group={group} state={summaryState} missingClips={missingClips} />
                    ) : null}
                    <RecordingReportNotice
                      report={recordingReportsByGroup[group.id]}
                      variant="light"
                      className="mt-0.5"
                    />
                    {group.clipCount > 1 && missingState !== "missing" ? (
                      <Button
                        size="sm"
                        variant="secondary"
                        loading={busy === "merge:" + group.id}
                        loadingLabel={t("media.merging")}
                        disabled={!!busy || mergeSubmitting}
                        onClick={() => void mergeGroup(group)}
                        className="mt-1 w-full justify-center"
                      >
                        {t("media.mergeThisSession", { n: group.clipCount })}
                      </Button>
                    ) : null}
                    <div className="mt-auto flex items-center justify-between gap-2 pt-0.5 text-meta text-faint">
                      <span className="font-mono tabular-nums">{formatDate(item.startedAt)}</span>
                      {!missingState ? <span className="shrink-0 font-mono tabular-nums">{formatSize(group.size)}</span> : null}
                    </div>
                    {missingClips > 0 && !filtered && (
                      <div className="text-meta text-faint">
                        {t("media.partialTotals", { loaded: group.clips.length, total: group.clipCount })}
                      </div>
                    )}
                    {group.clipCount > 1 && !isPlaying ? (
                      <div className="text-meta text-faint">
                        {t("media.clipCount", { n: group.clipCount })}
                      </div>
                    ) : null}
                    {isPlaying ? <div className="text-meta text-accent-text">{t("media.playing")}</div> : null}
                  </div>
                </article>
              );
            })}
          </div>
        )
      }

      {!(loading && !hasLoaded) && items.length > 0 && loadedRows < total ? (
        <div className="flex justify-center pb-2">
          <Button
            size="sm"
            variant="secondary"
            disabled={loadingMore || loading || refreshing}
            onClick={() => void loadFiles(loadedRows)}
          >
            {loadingMore ? t("common.loading") : t("media.loadMore")}
          </Button>
        </div>
      ) : null}

      </PageBody>

      {playing
        ? createPortal(
            <div
              ref={theaterRef}
              role="dialog"
              aria-modal="true"
              aria-label={t("media.theater")}
              tabIndex={-1}
              className="fixed inset-0 z-[45] flex animate-fade-in flex-col bg-player-bg text-white outline-none"
            >
              <header
                data-tauri-drag-region
                style={{ paddingLeft: isMac ? 78 : undefined, paddingRight: isWin ? 0 : undefined }}
                className="flex h-14 shrink-0 items-center gap-2 border-b border-white/10 bg-player-chrome px-2.5"
              >
                <button
                  type="button"
                  onClick={() => void closePlay()}
                  title={t("media.backToLibrary")}
                  className="focus-ring flex h-8 shrink-0 items-center gap-1.5 rounded-ctl px-2 text-body text-white/65 transition-colors hover:bg-white/10 hover:text-white"
                >
                  <IconBack />
                  <span>{t("media.backToLibrary")}</span>
                </button>

                <span aria-hidden className="mx-0.5 h-5 w-px shrink-0 bg-white/10" />

                <div data-tauri-drag-region className="min-w-0 flex-1">
                  <div data-tauri-drag-region className="flex min-w-0 items-center gap-2">
                    <h1 data-tauri-drag-region className="truncate text-strong font-medium leading-5 text-white/90">
                      {playing.item.title || playing.item.hostName || playing.item.id}
                    </h1>
                    {theaterClipCount === 1 && (theaterReport?.retainedChat ?? 0) > 0 ? (
                      <span role="status" className="shrink-0 text-caption text-player-warning">
                        {t("recordingReport.chatPlayback", { n: theaterReport?.retainedChat })}
                      </span>
                    ) : null}
                  </div>
                  <div data-tauri-drag-region className="mt-0.5 flex min-w-0 items-center gap-1.5 overflow-hidden whitespace-nowrap text-meta leading-4 text-white/40">
                    <span className="shrink-0 text-white/55">{t("media.theater")}</span>
                    <span aria-hidden>·</span>
                    <span className="shrink-0">
                      {t("platformName." + playing.item.platform, { defaultValue: playing.item.platform })}
                    </span>
                    <span aria-hidden>·</span>
                    <span className="min-w-0 truncate text-white/60" title={playingHeaderSpecLabel}>
                      {playingHeaderSpecLabel}
                    </span>
                    <span aria-hidden>·</span>
                    <span className="shrink-0 font-mono tabular-nums">{formatDate(playing.item.startedAt)}</span>
                    <span aria-hidden>·</span>
                    <span className="shrink-0 font-mono tabular-nums">{formatDuration(playingDurationMs)}</span>
                    <span aria-hidden>·</span>
                    <span className="shrink-0 font-mono tabular-nums">{formatSize(playingSize)}</span>
                    {clipTotal > 1 ? (
                      <>
                        <span aria-hidden>·</span>
                        <span className="shrink-0">
                          {clipPosition}
                        </span>
                      </>
                    ) : null}
                  </div>
                </div>

                <div className="flex shrink-0 items-center gap-1">
                  <div
                    className="mr-1 flex h-8 shrink-0 items-center gap-1.5 rounded-ctl px-1.5 text-caption text-white/70"
                    style={
                      {
                        "--control-track": "rgba(255, 255, 255, 0.22)",
                        "--control-track-hover": "rgba(255, 255, 255, 0.32)",
                        "--control-thumb": "#ffffff",
                        "--foreground": "#ffffff",
                      } as CSSProperties
                    }
                    title={t("settings.autoPlaySameGroupHint")}
                  >
                    <Switch
                      checked={autoPlaySameGroup}
                      onChange={changeAutoPlayPreference}
                      label={t("settings.autoPlaySameGroup")}
                      disabled={autoPlaySaving || !onAutoPlaySameGroupChange}
                    />
                    <span className="hidden select-none whitespace-nowrap sm:inline">
                      {t("settings.autoPlaySameGroup")}
                    </span>
                    <span className="sr-only">{t("settings.autoPlaySameGroupHint")}</span>
                  </div>
                  {playGroup && playClipIndex >= 0 && playGroup.clips.length > 1 ? (
                    <div className="mr-1 flex h-8 items-center rounded-panel border border-white/10 bg-white/[0.06]">
                      <button
                        type="button"
                        disabled={!prevClip}
                        onClick={() => prevClip && void switchClip(prevClip)}
                        title={prevClip ? clipLabel(prevClip, playing.variant) : t("media.noPreviousClip")}
                        aria-label={prevClip ? clipLabel(prevClip, playing.variant) : t("media.noPreviousClip")}
                        className="focus-ring flex h-full w-7 items-center justify-center rounded-l-card text-white/70 transition-colors hover:bg-white/10 hover:text-white disabled:cursor-not-allowed disabled:opacity-30 disabled:hover:bg-transparent"
                      >
                        <IconChevron direction="left" />
                      </button>
                      <span className="min-w-[34px] px-0.5 text-center font-mono text-meta tabular-nums text-white/45">
                        {clipNumber}/{clipTotal}
                      </span>
                      <button
                        type="button"
                        disabled={!nextClip}
                        onClick={() =>
                          nextClip &&
                          void switchClip(nextClip, { allowOverlap: nextClipIsDirect, manualNext: true })
                        }
                        title={nextClip ? clipLabel(nextClip, playing.variant) : t("media.noNextClip")}
                        aria-label={nextClip ? clipLabel(nextClip, playing.variant) : t("media.noNextClip")}
                        className="focus-ring flex h-full w-7 items-center justify-center rounded-r-card text-white/70 transition-colors hover:bg-white/10 hover:text-white disabled:cursor-not-allowed disabled:opacity-30 disabled:hover:bg-transparent"
                      >
                        <IconChevron direction="right" />
                      </button>
                    </div>
                  ) : null}

                  {supportsChat && <button
                    type="button"
                    ref={chatTrigger}
                    data-theme="dark"
                    aria-pressed={chatOpen}
                    aria-label={t("media.chat.title")}
                    title={t(chatOpen ? "watch.danmakuList.close" : "watch.danmakuList.open")}
                    onClick={() => setChat(!chatOpen)}
                    className={cx(
                      "focus-ring flex h-8 shrink-0 items-center gap-1.5 rounded-ctl px-2 text-body",
                      chatOpen ? "bg-accent/15 text-accent-text" : "text-white/65 hover:bg-white/10 hover:text-white",
                    )}
                  >
                    <MessageSquareText size={16} aria-hidden />
                    <span className="hidden md:inline">{t("media.chat.title")}</span>
                  </button>}
                  <button
                    type="button"
                    onClick={() => setInfoOpen((value) => !value)}
                    aria-pressed={infoOpen}
                    title={infoOpen ? t("media.hideDetails") : t("media.details")}
                    className={cx(
                      "focus-ring flex h-8 items-center gap-1.5 rounded-ctl px-2 text-body transition-colors",
                      infoOpen
                        ? "bg-white/10 text-white"
                        : "text-white/65 hover:bg-white/10 hover:text-white",
                    )}
                  >
                    <IconInfo />
                    <span>{infoOpen ? t("media.hideDetails") : t("media.details")}</span>
                  </button>

                  <button
                    type="button"
                    onClick={() => void revealRecording(playing.item)}
                    title={revealLabel}
                    aria-label={revealLabel}
                    className="focus-ring flex h-8 w-8 items-center justify-center rounded-ctl text-white/60 transition-colors hover:bg-white/10 hover:text-white"
                  >
                    <IconFolder />
                  </button>

                  <button
                    type="button"
                    onClick={() => void closePlay()}
                    title={t("media.close")}
                    aria-label={t("media.close")}
                    className="focus-ring flex h-8 w-8 items-center justify-center rounded-ctl text-white/60 transition-colors hover:bg-white/10 hover:text-white"
                  >
                    <MonitorX aria-hidden size={17} />
                  </button>
                </div>
                {isWin ? <WindowControls tone="dark" /> : null}
              </header>

              <div className="flex min-h-0 flex-1">
                <div className="relative min-w-0 flex-1 bg-black">
                  {playing.skipNotice || playing.retainNotice || autoNextNoticeForPlaying ? (
                    <div
                      role="status"
                      data-theme="dark"
                      className="absolute left-3 top-3 z-20 flex max-w-[calc(100%_-_1.5rem)] flex-wrap items-center gap-x-2 gap-y-1 rounded-badge border border-white/10 bg-black/70 px-3 py-1.5 text-caption leading-5 text-white/85 shadow-[var(--shadow-media)] backdrop-blur-sm"
                    >
                      {playing.skipNotice ? (
                        <>
                          <span>
                            {t("media.overlapSkipped", {
                              seconds: formatOverlapSeconds(playing.skipNotice.skippedMs),
                            })}
                          </span>
                          <button
                            type="button"
                            onClick={() => void replaySkippedFromStart()}
                            className="focus-ring rounded-badge font-medium text-accent-text transition-colors hover:text-white hover:underline"
                          >
                            {t("media.overlapReplay")}
                          </button>
                        </>
                      ) : playing.retainNotice?.kind === "protected" ? (
                        <span className="min-w-0 break-words">
                          {t("media.overlapProtected", {
                            prev: playing.retainNotice.prev,
                            next: playing.retainNotice.next,
                          })}
                        </span>
                      ) : playing.retainNotice ? (
                        <span className="min-w-0 break-words">
                          {t("media.overlapUnsafe", {
                            prev: playing.retainNotice.prev,
                            next: playing.retainNotice.next,
                          })}
                        </span>
                      ) : null}
                      {autoNextNoticeForPlaying ? (
                        <>
                          <span className="min-w-0 break-words">
                            {autoNextNoticeForPlaying.kind === "missing"
                              ? t(replayStopReason(
                                  playing.item.hasFile,
                                  autoNextManualDirect ? autoNextManualTarget?.hasFile : undefined,
                                  autoNextManualTarget && manualReplayVariant(autoNextManualTarget, playing.variant),
                                ))
                              : t("media.autoNextFailed")}
                          </span>
                          {autoNextManualTarget ? (
                            <button
                              type="button"
                              onClick={() =>
                                void switchClip(autoNextManualTarget, {
                                  allowOverlap: autoNextManualDirect,
                                  manualNext: true,
                                })
                              }
                              className="focus-ring rounded-badge font-medium text-accent-text transition-colors hover:text-white hover:underline"
                            >
                              {clipLabel(autoNextManualTarget, playing.variant)}
                            </button>
                          ) : null}
                        </>
                      ) : null}
                    </div>
                  ) : null}
                  {playbackSuspended ? (
                    <div role="status" className="absolute inset-0 grid place-items-center text-body text-white/70">
                      {t("media.processing")}
                    </div>
                  ) : (
                    <Player
                      url={playing.playback.url}
                      key={playing.playbackId}
                      playbackId={playing.playbackId}
                      replayControls={replayControls}
                      workspaceFullscreen={isTauri() ? { active: fullscreen, toggle: () => void workspace.current?.toggle() } : undefined}
                      watchedPrefixMs={playing.skipNotice?.skippedMs}
                      volume={volume}
                      onVolumeChange={changeVolume}
                      playbackRate={playbackRate}
                      onPlaybackRateChange={setPlaybackRate}
                      onStatsChange={
                        infoOpen && playbackInfoOpen && playingSourceKey
                          ? (next) => handlePlaybackStats(playingSourceKey, next)
                          : undefined
                      }
                      onFatal={(detail) =>
                        notify.error(
                          formatPlaybackError(
                            detail,
                            "replay",
                            (key) => t(key),
                            i18n.resolvedLanguage ?? i18n.language,
                          ).fullText,
                          t("media.playFailed"),
                        )
                      }
                      durationMs={playingDurationMs}
                      startMs={playing.playback.startMs}
                      windowMs={playing.playback.windowMs}
                      startAtSec={playing.playback.offsetMs / 1000}
                      seekRevision={seekRevision}
                      startPaused={playing.startPaused}
                      onSeek={(positionMs, options) => {
                        // 当前段的自然续窗不能覆盖用户刚指定的另一段。
                        if (desiredPlayRef.current?.id === playing.item.id) void seekTo(playing.item, positionMs, options);
                      }}
                      onManualSeek={followReplayChat}
                      onPositionChange={handlePlayPositionChange}
                      onPlayingChange={setVideoPlaying}
                      onSeeked={() => setSeekRevision((value) => value + 1)}
                      onWatchRange={handleWatchRange}
                      onClipFinished={handleClipFinished}
                      hotkeys
                      supportsDanmaku={supportsChat}
                      danmakuEnabled={
                        supportsChat && !burnedVariant &&
                        showOverlay &&
                        ((playing.item.danmakuCount ?? 0) > 0 || (danmakuTrack?.length ?? 0) > 0)
                      }
                      danmakuToggleLabel={chatOpen
                        ? t(showOverlay ? "watch.danmakuList.hideOverlay" : "watch.danmakuList.showOverlay")
                        : undefined}
                      onToggleDanmaku={
                        supportsChat && !burnedVariant &&
                        ((playing.item.danmakuCount ?? 0) > 0 || (danmakuTrack?.length ?? 0) > 0)
                          ? () => (chatOpen ? setOverlayWithChat : setDanmakuOn)((value) => !value)
                          : undefined
                      }
                      overlay={
                        danmakuTrack ? (readPositionMs) => (
                          <div className="pointer-events-none absolute inset-0">
                            <DanmakuCanvas
                              key={`${playing.item.id}:${playing.variant}`}
                              enabled={!burnedVariant && showOverlay}
                              messages={danmakuTrack}
                              positionMs={playPosition}
                              readPositionMs={readPositionMs}
                              seekRevision={seekRevision}
                              windowBounds={danmakuWindow ?? undefined}
                              paused={!videoPlaying}
                            />
                          </div>
                        ) : null
                      }
                    />
                  )}
                </div>

                {supportsChat && chatEnabled && (
                  <ReplayDanmakuList
                    key={playingGroupId}
                    ref={chatHandle}
                    groupId={playing.item.groupId || playing.item.id}
                    sessionId={playing.item.id}
                    variant={playing.variant}
                    clipIndex={playing.item.clipIndex}
                    visible={chatOpen}
                    playing={videoPlaying}
                    position={playPosition}
                    revision={chatRevision}
                    trackSource={trackSource}
                    switching={playBusy !== null}
                    track={danmakuTrack}
                    from={danmakuWindow?.from ?? 0}
                    failed={!!danmakuWindow?.failed && !danmakuLoading}
                    hasTrack={!!playing.item.danmakuPath}
                    retry={() => loadDanmakuWindow(playPosition)}
                    jump={(id, ms) => void jumpToChat(id, ms)}
                    close={() => { setChat(false); chatTrigger.current?.focus(); }}
                  />
                )}
                {infoOpen ? (
                  <aside className="flex w-[344px] shrink-0 flex-col overflow-y-auto border-l border-white/10 bg-player-chrome">
                    <div className="sticky top-0 z-10 flex h-10 shrink-0 items-center justify-between border-b border-white/10 bg-player-chrome/95 px-4 backdrop-blur">
                      <h2 className="text-caption font-medium tracking-wide text-white/70">{t("media.details")}</h2>
                      <button
                        type="button"
                        onClick={() => setInfoOpen(false)}
                        title={t("media.hideDetails")}
                        aria-label={t("media.hideDetails")}
                        className="focus-ring flex h-6 w-6 items-center justify-center rounded-ctl text-white/45 transition-colors hover:bg-white/10 hover:text-white"
                      >
                        <IconClose />
                      </button>
                    </div>

                    <section className="border-b border-white/10 px-4 py-3.5">
                      <h3 className="text-micro font-semibold uppercase tracking-[0.14em] text-white/35">
                        {t("media.overview")}
                      </h3>
                      <dl className="mt-2.5 space-y-1.5">
                        <DetailRow
                          label={t("media.colPlatform")}
                          value={t("platformName." + playing.item.platform, { defaultValue: playing.item.platform })}
                        />
                        <DetailRow
                          label={t(burnedVariant ? "media.originalSpecLabel" : "media.specLabel")}
                          value={playingSpecLabel}
                          title={playingSpecLabel}
                          wrap
                        />
                        <DetailRow label={t("media.colDuration")} value={formatDuration(playingDurationMs)} mono />
                        <DetailRow label={t("media.colSize")} value={formatSize(playingSize)} mono />
                        <DetailRow label={t("media.colDate")} value={formatDate(playing.item.startedAt)} mono />
                        {clipTotal > 1 ? (
                          <DetailRow
                            label={t("media.clipCount", { n: theaterClipCount })}
                            value={clipPosition}
                            mono
                          />
                        ) : null}
                      </dl>
                      <div className="mt-3 border-t border-white/10 pt-2.5">
                        <button
                          type="button"
                          aria-expanded={playbackInfoOpen}
                          onClick={() => setPlaybackInfoOpen((value) => !value)}
                          className="focus-ring flex h-7 w-full items-center justify-between rounded-ctl text-caption text-white/60 transition-colors hover:text-white"
                        >
                          <span>{t("watch.playback.info")}</span>
                          <span
                            aria-hidden
                            className={cx(
                              "inline-flex transition-transform duration-150",
                              playbackInfoOpen && "rotate-180",
                            )}
                          >
                            <IconChevronDown />
                          </span>
                        </button>
                        {playbackInfoOpen ? (
                          <div className="mt-1.5">
                            {playbackInfoRows.length > 0 ? (
                              <dl className="space-y-1.5">
                                {playbackInfoRows.map((row) => (
                                  <DetailRow
                                    key={row.key}
                                    label={t(PLAYBACK_INFO_LABEL[row.key])}
                                    value={row.value}
                                    mono
                                  />
                                ))}
                              </dl>
                            ) : (
                              <p className="text-caption text-white/40">
                                {t("mediaSpec.resolutionPending")}
                              </p>
                            )}
                          </div>
                        ) : null}
                      </div>
                    </section>

                    {theaterClipCount > 1 || theaterReport ? (
                      <section className="border-b border-white/10 px-4 py-3.5">
                        <h3 className="text-micro font-semibold uppercase tracking-[0.14em] text-white/35">
                          {t("recordingReport.title")}
                        </h3>
                        <div className="mt-2">
                          <RecordingReportNotice
                            report={theaterReport}
                            variant="dark"
                            detail
                            segments={theaterClipCount > 1 ? theaterClipCount : undefined}
                          />
                        </div>
                      </section>
                    ) : null}

                    {theaterClipCount > 1 && playGroup && playGroup.clips.length > 0 ? (
                      <section className="border-b border-white/10 px-4 py-3.5">
                        <div className="flex items-baseline justify-between gap-2">
                          <h3 className="text-micro font-semibold uppercase tracking-[0.14em] text-white/35">
                            {t("media.clipSpecs")}
                          </h3>
                          <span className="font-mono text-meta tabular-nums text-white/30">
                            {t("media.clipCount", { n: playGroup.clips.length })}
                          </span>
                        </div>
                        <ul className="mt-2 space-y-1">
                          {playGroup.clips.map((clip) => {
                            const active = clip.id === playing.item.id;
                            const spec = mediaSpecLabel(clipSpecInput(clip));
                            return (
                              <li key={clip.id}>
                                <button
                                  type="button"
                                  disabled={!manualReplayVariant(clip)}
                                  aria-current={active ? "true" : undefined}
                                  onClick={() => {
                                    if (!active) void switchClip(clip);
                                  }}
                                  className={cx(
                                    "focus-ring flex w-full flex-col gap-0.5 rounded-card border px-2.5 py-1.5 text-left transition-colors disabled:cursor-not-allowed disabled:opacity-40",
                                    active
                                      ? "border-accent/50 bg-white/[0.08] text-white"
                                      : "border-white/10 bg-white/[0.02] text-white/70 hover:bg-white/[0.06] hover:text-white/90",
                                  )}
                                >
                                  <div className="flex items-baseline justify-between gap-2">
                                    <span className="shrink-0 text-meta font-medium leading-4">
                                      {active ? t("media.clipIndex", { n: clip.clipIndex + 1 }) : clipLabel(clip, playing.variant)}
                                    </span>
                                    <span className="shrink-0 font-mono text-meta tabular-nums text-white/40">
                                      {active ? formatDuration(playingDurationMs) : clip.hasFile ? formatDuration(clip.durationMs) : "—"}
                                    </span>
                                  </div>
                                  <span className="min-w-0 break-words text-meta leading-4 text-white/55">
                                    {spec}
                                  </span>
                                </button>
                              </li>
                            );
                          })}
                        </ul>
                        {playGroup.clips.length < theaterClipCount ? (
                          <p className="mt-1.5 break-words text-meta leading-4 text-white/40">
                            {t("media.partialTotals", {
                              loaded: playGroup.clips.length,
                              total: theaterClipCount,
                            })}
                          </p>
                        ) : null}
                      </section>
                    ) : null}

                    <section className="border-b border-white/10 px-4 py-3.5">
                      <div className="flex items-baseline justify-between gap-2">
                        <h3 className="text-micro font-semibold uppercase tracking-[0.14em] text-white/35">
                          {t("media.playbackSource")}
                        </h3>
                        <span className="font-mono text-meta text-white/30">
                          {t(VARIANT_LABEL[playing.variant])}
                        </span>
                      </div>
                      <div className={cx("mt-2 grid gap-1 rounded-panel bg-white/[0.05] p-1", supportsChat ? "grid-cols-3" : "grid-cols-2")}>
                        <button
                          type="button"
                          disabled={playBusy !== null || playing.variant === "main" || !playing.item.hasFile}
                          title={!playing.item.hasFile ? t("media.missing") : undefined}
                          onClick={() => void switchVariant("main")}
                          className={cx(
                            "focus-ring flex h-7 items-center justify-center rounded-card text-caption transition-colors disabled:cursor-not-allowed disabled:opacity-40",
                            playing.variant === "main"
                              ? "bg-white/10 text-white"
                              : "text-white/55 hover:bg-white/[0.06] hover:text-white/85",
                          )}
                        >
                          {t("media.mainFile")}
                        </button>
                        <button
                          type="button"
                          disabled={playBusy !== null || playing.variant === "source" || !playing.item.hasSource}
                          onClick={() => void switchVariant("source")}
                          className={cx(
                            "focus-ring flex h-7 items-center justify-center rounded-card text-caption transition-colors disabled:cursor-not-allowed disabled:opacity-40",
                            playing.variant === "source"
                              ? "bg-white/10 text-white"
                              : "text-white/55 hover:bg-white/[0.06] hover:text-white/85",
                          )}
                        >
                          {t("media.sourceFile")}
                        </button>
                        {supportsChat && <button
                          type="button"
                          disabled={playBusy !== null || playing.variant === "burn" || !playing.item.hasBurn}
                          onClick={() => void switchVariant("burn")}
                          title={playing.item.hasBurn ? undefined : t("media.noBurnVariant")}
                          className={cx(
                            "focus-ring flex h-7 items-center justify-center rounded-card text-caption transition-colors disabled:cursor-not-allowed disabled:opacity-40",
                            playing.variant === "burn"
                              ? "bg-white/10 text-white"
                              : "text-white/55 hover:bg-white/[0.06] hover:text-white/85",
                          )}
                        >
                          {t("media.burnVariant")}
                        </button>}
                      </div>
                      <p
                        className="mt-2 truncate font-mono text-meta leading-4 text-white/35"
                        title={
                          playing.variant === "source"
                            ? playing.item.sourcePath ?? playing.item.path
                            : playing.variant === "burn"
                              ? playing.item.burnPath ?? ""
                              : playing.item.path
                        }
                      >
                        {baseName(
                          playing.variant === "source"
                            ? playing.item.sourcePath ?? playing.item.path
                            : playing.variant === "burn"
                              ? playing.item.burnPath ?? ""
                              : playing.item.path,
                        )}
                      </p>
                      {playing.item.burnState === "failed" || playing.item.burnState === "cancelled" ? (() => {
                        const lang = i18n.resolvedLanguage ?? i18n.language;
                        const tr = (key: string, params?: Record<string, string>) =>
                          params ? t(key, params) : t(key);
                        const detail =
                          playing.item.burnState === "cancelled"
                            ? canRetryBurn
                              ? t("media.burnCancelledRetryHint")
                              : null
                            : formatTaskFailureDisplay(
                                playing.item.burnError
                                  ? localizeTaskMessage(playing.item.burnError, tr, lang) ?? playing.item.burnError
                                  : null,
                                { action: "retry_burn", retryAllowed: canRetryBurn, taskKind: "burn", hasRun: false, surface: "media" },
                                tr,
                                lang,
                              ).fullText;
                        return (
                          <p className="mt-1 wrap-anywhere text-meta leading-4 text-player-warning/80">
                            {detail ??
                              (playing.item.burnState === "cancelled"
                                ? t("media.burnCancelled")
                                : t("media.burnFailed"))}
                          </p>
                        );
                      })() : null}
                      {playing.item.postState === "failed" || playing.item.postState === "cancelled" ? (() => {
                        const lang = i18n.resolvedLanguage ?? i18n.language;
                        const tr = (key: string, params?: Record<string, string>) =>
                          params ? t(key, params) : t(key);
                        const detail =
                          playing.item.postState === "cancelled"
                            ? canRetryPost
                              ? t("media.postCancelledRetryHint", { label: t("media.retry") })
                              : null
                            : formatTaskFailureDisplay(
                                playing.item.postError
                                  ? localizeTaskMessage(playing.item.postError, tr, lang) ?? playing.item.postError
                                  : null,
                                {
                                  action: "retry_post",
                                  retryAllowed: canRetryPost,
                                  retryLabel: t("media.retry"),
                                  taskKind: "post",
                                  postMode: playing.item.postMode ?? null,
                                  hasRun: false,
                                  surface: "media",
                                },
                                tr,
                                lang,
                              ).fullText;
                        return (
                          <p className="mt-1 wrap-anywhere text-meta leading-4 text-player-warning/80">
                            {detail ??
                              (playing.item.postState === "cancelled"
                                ? t("media.postCancelled")
                                : t("media.postFailed"))}
                          </p>
                        );
                      })() : null}
                    </section>

                    <section className="border-b border-white/10 px-4 py-3.5">
                      <div className="flex items-baseline justify-between gap-2">
                        <h3 className="text-micro font-semibold uppercase tracking-[0.14em] text-white/35">
                          {t("media.files")}
                        </h3>
                        <span className="font-mono text-meta text-white/30">{detailFiles.length}</span>
                      </div>
                      <div className="mt-2 space-y-1">
                        {detailFiles.length > 0 ? (
                          detailFiles.map((file) => {
                            const active = file.state === "present" && file.exists;
                            return (
                              <div key={file.path} className="flex min-w-0 items-center gap-2 text-meta leading-4">
                                <span className="w-9 shrink-0 text-white/35">
                                  {t(FILE_ROLE[file.role] ?? "media.derivedFile")}
                                </span>
                                {active ? (
                                  <button
                                    type="button"
                                    onClick={() => void revealFile(file)}
                                    title={file.path}
                                    className="focus-ring min-w-0 truncate text-left font-mono text-white/75 transition-colors hover:text-white hover:underline"
                                  >
                                    {baseName(file.path)}
                                  </button>
                                ) : (
                                  <span className="min-w-0 truncate text-white/30">
                                    {file.state === "deleted" ? t("media.fileDeleted") : t("media.fileMissing")}
                                  </span>
                                )}
                                <span className="ml-auto shrink-0 font-mono text-micro tabular-nums text-white/30">
                                  {file.format ? file.format.toUpperCase() + " · " : ""}
                                  {formatSize(file.size)}
                                </span>
                              </div>
                            );
                          })
                        ) : (
                          <div className="flex min-w-0 items-center gap-2 text-meta leading-4">
                            <span className="w-9 shrink-0 text-white/35">{t(fallbackFile?.label ?? "media.mainFile")}</span>
                            <button
                              type="button"
                              onClick={() => void revealRecording(playing.item)}
                              title={fallbackFile?.path ?? undefined}
                              className="focus-ring min-w-0 truncate text-left font-mono text-white/75 transition-colors hover:text-white hover:underline"
                            >
                              {baseName(fallbackFile?.path ?? "")}
                            </button>
                          </div>
                        )}
                      </div>
                    </section>

                    {supportsChat && <section className="border-b border-white/10 px-4 py-3.5">
                      <div className="flex items-baseline justify-between gap-2">
                        <h3 className="text-micro font-semibold uppercase tracking-[0.14em] text-white/35">
                          {t("media.danmakuTrack")}
                        </h3>
                        {playing.item.danmakuPath || danmakuLoading ? (
                          <span className="font-mono text-meta tabular-nums text-white/30">
                            {danmakuLoading
                              ? t("media.danmakuLoading")
                              : (playing.item.danmakuCount ?? 0) > 0
                                ? t("media.danmakuTrackCount", { n: playing.item.danmakuCount })
                                : danmakuTrack && danmakuTrack.length > 0
                                  ? t("media.danmakuTrackCount", { n: danmakuTrack.length })
                                  : t("media.danmakuEmpty")}
                          </span>
                        ) : null}
                      </div>
                      {playing.item.danmakuPath ? (
                        <button
                          type="button"
                          onClick={() =>
                            void mediaRevealFile(playing.item.id, playing.item.danmakuPath!).catch((err) =>
                              notify.error(err),
                            )
                          }
                          title={playing.item.danmakuPath}
                          className="focus-ring mt-1.5 flex w-full min-w-0 items-center gap-2 rounded-ctl px-1 py-1 text-left transition-colors hover:bg-white/[0.06]"
                        >
                          <IconFolder />
                          <span className="min-w-0 truncate font-mono text-meta text-white/55">
                            {baseName(playing.item.danmakuPath)}
                          </span>
                        </button>
                      ) : null}
                      {burnedVariant ? (
                        <p className="mt-2 text-meta leading-4 text-white/35">
                          {t("media.danmakuBurned")}
                        </p>
                      ) : null}
                      <ChatArchive
                        key={playing.item.id}
                        sessionId={playing.item.id}
                        canWhole={playingCanWhole}
                      />
                    </section>}

                    <section className="px-4 py-3.5">
                      <h3 className="text-micro font-semibold uppercase tracking-[0.14em] text-white/35">
                        {t("media.processing")}
                      </h3>
                      <p className="mt-1.5 min-w-0 break-words text-meta leading-4 text-white/50">
                        {!hasInput ? t("media.missingOriginalInput") : t(burnedVariant ? "media.processingOriginalInput" : "media.processingInput", {
                          spec: playingSpecLabel,
                        })}
                      </p>
                      <div className="mt-2 grid grid-cols-2 gap-1.5">
                        <DetailAction
                          disabled={busy !== null || playBusy !== null || !playing.item.hasFile || playing.item.path.endsWith(".mp4")}
                          onClick={() => void postOne("remux", playing.item)}
                        >
                          {t("media.remux")}
                        </DetailAction>
                        {supportsChat && <><DetailAction
                          disabled={busy !== null || playing.item.danmakuCount === 0}
                          onClick={() => void postOne("ass", playing.item)}
                        >
                          {t("media.exportAss")}
                        </DetailAction>
                        <DetailAction
                          disabled={busy !== null || !hasInput || burnPreflighting || playing.item.danmakuCount === 0}
                          onClick={() => openBurn(playing.item)}
                        >
                          {t(
                            burnSettings?.burnConfirm === false
                              ? "media.burnDanmakuQuick"
                              : "media.burnDanmaku",
                          )}
                        </DetailAction></>}
                        <DetailAction onClick={() => void revealRecording(playing.item)}>
                          {revealLabel}
                        </DetailAction>
                        {canRetryPost ? (
                          <DetailAction disabled={busy !== null || playBusy !== null} onClick={() => void retryOne(playing.item)}>
                            {t("media.retry")}
                          </DetailAction>
                        ) : null}
                        {canRetryBurn ? (
                          <DetailAction disabled={busy !== null} onClick={() => void burnRetryOne(playing.item)}>
                            {t("media.retryBurn")}
                          </DetailAction>
                        ) : null}
                        {canDeleteSource ? (
                          <DetailAction
                            tone="danger"
                            disabled={busy !== null || playBusy !== null}
                            onClick={() => changeRemoval({ kind: "source", item: playing.item, playbackId: playing.playbackId })}
                          >
                            {t("media.deleteSource")}
                          </DetailAction>
                        ) : null}
                      </div>

                      {playingPostJob ? (
                        <div className="mt-2 flex items-center gap-2 font-mono text-meta tabular-nums text-white/40">
                          <span>
                            {playingPostJob.stage === "queued"
                              ? t("media.postQueued")
                              : playingPostJob.percent + "%"}
                          </span>
                          {playingPostJob.state === "queued" || playingPostJob.state === "running" ? (
                            <button
                              type="button"
                              onClick={() => void cancelOne(playing.item)}
                              className="focus-ring font-sans text-accent-text hover:underline"
                            >
                              {t("media.cancelPost")}
                            </button>
                          ) : null}
                          {playingPostJob.message ? (() => {
                            const safeJobMessage = localizeTaskMessage(
                              playingPostJob.message,
                              (key, params) => (params ? t(key, params) : t(key)),
                              i18n.resolvedLanguage ?? i18n.language,
                            ) ?? sanitizeDisplayText(playingPostJob.message);
                            return (
                              <span className="truncate font-sans text-rec" title={safeJobMessage}>
                                {safeJobMessage}
                              </span>
                            );
                          })() : null}
                        </div>
                      ) : null}

                      <div className="mt-3 border-t border-white/10 pt-3">
                        <button
                          type="button"
                          disabled={busy !== null || playBusy !== null || !playGroup || playGroup.clips.length !== theaterClipCount}
                          onClick={() => {
                            if (!playGroup || playGroup.clips.length !== theaterClipCount) return;
                            changeRemoval({
                              kind: "permanent", item: playing.item, playbackId: playing.playbackId,
                              ids: playGroup.clips.map((clip) => clip.id),
                            });
                          }}
                          className="focus-ring flex h-8 w-full items-center justify-center rounded-ctl border border-rec/25 text-caption text-rec transition-colors hover:bg-rec/10 disabled:cursor-not-allowed disabled:opacity-40"
                        >
                          {t("media.deleteAll")}
                        </button>
                      </div>

                      <p className="mt-3 text-meta leading-4 text-white/25">
                        {t(supportsChat ? "media.hotkeysHint" : "media.hotkeysHintNoChat")}
                      </p>
                    </section>
                  </aside>
                ) : null}
              </div>
            </div>,
            document.body,
          )
        : null}

      <Dialog open={removal !== null} onOpenChange={(open) => { if (!open) changeRemoval(null); }}>
        <DialogContent
          title={removalKeys ? t(removalKeys[0]) : ""}
          description={removalKeys ? t(removalKeys[1]) : undefined}
        >
          {removal && removalKeys ? (
            <div className="space-y-4">
              <div className="space-y-1 text-caption">
                <p className="truncate text-ink" title={removal.item.title || removal.item.hostName}>
                  {removal.item.title || removal.item.hostName}
                </p>
                <p className="break-words text-muted">
                  {formatDate(removal.item.startedAt)} · {removal.kind === "source"
                    ? baseName(removal.item.sourcePath ?? "")
                    : t("media.clipCount", { n: removal.ids.length, count: removal.ids.length })}
                </p>
              </div>
              <div className="flex flex-wrap justify-end gap-2">
                <Button variant="secondary" onClick={() => changeRemoval(null)}>{t("media.cancel")}</Button>
                <Button
                  variant="danger"
                  disabled={busy !== null || playBusy !== null}
                  onClick={() => void confirmRemoval(removal)}
                >
                  {t(removalKeys[2])}
                </Button>
              </div>
            </div>
          ) : null}
        </DialogContent>
      </Dialog>

      <MergeTranscodeDialog
        pending={mergeConfirm}
        submitting={mergeSubmitting}
        onCancel={cancelMergeConfirm}
        onConfirm={() => void (mergeConfirm?.failed ? retryMerge() : confirmMerge())}
      />

      <BurnDialog
        open={burnDialogOpen}
        item={burnItem}
        settings={burnSettings}
        onOpenChange={(open) => {
          setBurnDialogOpen(open);
          if (!open) setBurnItem(null);
        }}
        onStart={(item, options) => {
          void postOne("burn", item, options);
        }}
      />
    </PageShell>
  );
}
