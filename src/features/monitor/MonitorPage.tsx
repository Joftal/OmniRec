import { soopSourceHint } from "../../lib/soopSource";
import { isSoopRoomPasswordErrorCode } from "../../lib/soopRoomPassword";
import { SoopSignInDialog } from "../settings/SoopSignIn";
import { SoopRoomPassword } from "./SoopRoomPassword";
import { pollWhileVisible } from "../../lib/windowPolling";
import { describeError, sanitizeDisplayText } from "../../lib/describeError";
import { onWindowVisibility } from "../../lib/ipc";
import { layerHandlesKey } from "../../lib/keyboard";
import { activateFocusTrap } from "../../lib/focusTrap";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { FilePlay } from "lucide-react";
import { Button, Switch, cx } from "../../components/ui/Controls";
import { Checkbox } from "../../components/arc/checkbox/checkbox";
import { FloatingButtonGroup } from "../../components/arc/floating-button-group/floating-button-group";
import { useNotify } from "../../lib/notify";
import { DropdownMenu } from "../../components/arc/dropdown-menu/dropdown-menu";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { HoldToConfirm } from "../../components/arc/hold-to-confirm/hold-to-confirm";
import { SelectMenu, type SelectOption } from "../../components/ui/SelectMenu";
import PageEmpty from "../../components/ui/PageEmpty";
import EmptyArt from "../../components/ui/EmptyArt";
import InfoTip from "../../components/ui/InfoTip";
import TagBadge from "../../components/ui/TagBadge";
import { FilterChip, PageChip, PageSearch, PageShell, PageToolbar } from "../../components/ui/PageShell";
import { LayoutGlyph, type LayoutKind } from "../../components/ui/LayoutGlyph";
import AddRoomDialog from "./AddRoomDialog";
import DouyinPoolDialog from "./DouyinPoolDialog";
import ImportFollowsDialog from "./ImportFollowsDialog";
import RoomRules from "./RoomRules";
import InlineNote from "./InlineNote";
import InlineTags from "./InlineTags";
import { parseTags, type GlobalSplitDefaults } from "./roomRuleInput";
import {
  douyinPoolList,
  isTauri,
  mediaReveal,
  monitorStatus,
  onRecordingProgress,
  onRoomChanged,
  onRoomsChanged,
  openUrl,
  recordStart,
  recordStop,
  removedRooms,
  roomRestore,
  type RemovedRoom,
  type RoomRecord,
  recordingUsage,
  roomStreamOptions,
  roomRefresh,
  roomRemove,
  roomSetAutoRecord,
  roomSetMonitor,
  roomSetLine,
  roomSetQuality,
  roomsList,
  sessionSummary,
  settingsGet,
  viewOpen,
  type DouyinFollow,
  type LineInfo,
  type MonitorStatus,
  type QualityInfo,
  type RecordingUsage,
  type RoomView,
  type SessionSummary,
} from "../../lib/ipc";
import {
  codecLabel,
  qualityCodecSupported,
  recordingCodecLabel,
  sourceFormatLabel,
} from "../../lib/codecSupport";
import {
  lineText,
  qualityPendingText,
  qualityText,
  unavailableQualityHint,
} from "../../lib/platformText";
import {
  HIGHEST_QUALITY_QN,
  isRoomNotLiveError,
  lineChoiceValue as lineOptionValue,
  lineEstimateHasDetails,
  lineStateKey,
  resolveLineChoiceValue,
  resolveLineState,
  resolveQualityLabel,
  usableQualityName,
  withSingleHighestQualityOption,
  type LineLoadState,
} from "./streamChoiceText";
import { liveDurationHub, taskDisplayDurationMs } from "./liveDuration";
import { mediaSpecLabel } from "../recording/mediaSpec";
import { recordingSpecLines, stripQualityMediaSuffix } from "../recording/mediaSpecCore";
import { formatRecordingReport } from "../recording/recordingReport";
import { RecordingReportNotice } from "../recording/RecordingReportNotice";
import { useRecordingReports } from "../recording/useRecordingReports";
import {
  appendMonitorDiagnostics,
  expandMonitorReportChangedIds,
  formatActualLineLabel,
  formatLineOptionLabels,
  monitorReportIdForView,
  resolveRoomMediaSpec,
  roomTimeLabel,
} from "./roomMediaSpec";
import { formatRestore, parseRestoreInfo } from "./restoreState";
import { liveStatus, recordingGapStatus, recordingStatus } from "./roomStatus";
import { SoopAccess, soopPeriodText } from "../../components/SoopAccess";
import { RoomViewSync } from "./roomViewPatch";
import {
  confirmedRoomTitle,
  displayRoomTitle,
  isLiveTitleMissing,
  parseRoomTitleState,
} from "./roomTitleState";
import { addBusyKey, removeBusyKey } from "../../lib/busySet";
import { usePlatformImage } from "../../lib/platformImage";
import { clockMs, datetime, dateTimeParts, pad, recordedClock } from "../recording/recordingTime";
import { STATUS_TEXT, StatusLabel, WaitingRemaining } from "../recording/RecordingStatus";
import { isProxyError } from "../../lib/appNoticeFormat";

const PLATFORMS = ["bilibili", "douyu", "huya", "douyin", "soop"];
const PLATFORM_DOT: Record<string, string> = {
  bilibili: "#22a7f0",
  douyu: "#ff7a1a",
  huya: "#f5a623",
  soop: "#007ac5",
  douyin: "#ff2d6f",
};

// 表头和行使用同一套网格。时间分行后把余量留给主播，封面、状态和操作区保持稳定。
const STATUS_COLUMNS = { "zh-CN": "68px 96px", "en-US": "58px 132px" };
const COLUMN_GAP = "clamp(4px, 1vw - 8px, 6px)";
const RULE_WIDTH = "clamp(68px, 10vw - 50px, 108px)";
// 窄窗口仍给常见的高帧率档名单独留一行。更长的名称和恢复状态允许换行。
const QUALITY_WIDTH = "clamp(132px, 10vw + 14px, 144px)";
// 搜索时把平台中文名与常见别名一起算进去，输入「B站」也能命中。
const PLATFORM_ALIASES: Record<string, string> = {
  bilibili: "b站 bilibili 哔哩哔哩",
  douyu: "斗鱼 douyu",
  huya: "虎牙 huya",
  soop: "soop 숲",
  douyin: "抖音 douyin",
};

type LineOption = LineInfo & { lineId?: string | null };
type ActiveRecording = NonNullable<RoomView["recording"]> & {
  savedLine?: string | null;
  qualityState?: string | null;
};
type RecordMenuSettings = GlobalSplitDefaults & {
  defaultRecordQn: number;
  recordCodec: string;
  recordSourceFormat: string;
};
type StreamOptionsSnapshot = {
  roomId: string;
  /** 查询时房间保存的原始 qn（0 表示跟随全局） */
  qn: number;
  /** 本次菜单实际依据的有效录制目标/观看目标 */
  effectiveQn: number;
  recording: boolean;
  /** 房间/场次标识：换场或切换录制会话后旧预览失效 */
  sceneKey: string;
  /** 查询时保存的编码与源格式偏好；观看查询为空串 */
  codec: string;
  sourceFormat: string;
  request: number;
  qualities: QualityInfo[];
  lines: LineOption[];
};
/** 录制「跟随全局」当前固定解析为最高可用；只有房间 recordQn=0 才是跟随全局。 */
const RECORD_FOLLOW_GLOBAL_QN = HIGHEST_QUALITY_QN;

function roomSceneKey(view: RoomView | null | undefined): string {
  if (!view) return "";
  const broadcast = view.room.platform === "soop" ? view.room.internalRoomId : "";
  return `${broadcast ?? ""}:${view.room.isLive}:${view.room.startedAt ?? "offline"}:${view.recording?.sessionId ?? "none"}`;
}

function recordSettingsSignature(settings: RecordMenuSettings | null): string {
  if (!settings) return "";
  return `${settings.defaultRecordQn}|${settings.recordCodec}|${settings.recordSourceFormat}`;
}

function effectiveRecordQn(room: RoomRecord, settings: RecordMenuSettings | null): number {
  return room.recordQn === 0 ? (settings?.defaultRecordQn ?? RECORD_FOLLOW_GLOBAL_QN) : room.recordQn;
}

function preferenceCodecLabel(codec: string, autoLabel: string): string {
  return codec === "auto" ? autoLabel : recordingCodecLabel(codec) || autoLabel;
}

function preferenceFormatLabel(format: string, autoLabel: string): string {
  return format === "auto" ? autoLabel : sourceFormatLabel(format) || autoLabel;
}

// 行内动作组比 Arc 默认 sm 再紧一档，保留英文 Watch/Record 的空间。
const ROW_ACTION_GROUP_STYLE = {
  "--fbg-h": "28px",
  "--fbg-pad": "2px",
  "--fbg-gap": "2px",
  "--fbg-pad-x": "8px",
  "--fbg-outer": "8px",
  "--fbg-radius": "6px",
} as CSSProperties;
const ROW_H = 76;

/**
 * 录制有效时长只读后端快照里的已写入媒体时长：断流/等待期间后端冻结，前端不再按墙钟推算。
 * watcher 的轻量事件只更新同一房间+会话的时长组件，切段/重开后旧会话事件不会串入。
 */
function LiveDuration({
  roomId,
  sessionId,
  mediaDurationMs,
  taskElapsedBaseMs,
}: {
  roomId: string;
  sessionId: string;
  mediaDurationMs: number | null | undefined;
  taskElapsedBaseMs?: number | null;
}) {
  const sessionKey = `${roomId}\u0000${sessionId}`;
  const [live, setLive] = useState<{ key: string; mediaDurationMs: number } | null>(null);
  useEffect(() => {
    if (!isTauri()) return;
    let active = true;
    const unsubscribe = liveDurationHub.subscribe(roomId, sessionId, onRecordingProgress, (next) => {
      if (active) setLive({ key: sessionKey, mediaDurationMs: next });
    });
    return () => {
      active = false;
      unsubscribe();
    };
  }, [sessionKey, roomId, sessionId]);
  const liveMs = live?.key === sessionKey ? live.mediaDurationMs : 0;
  const sessionMs = Math.max(0, mediaDurationMs ?? 0, liveMs);
  // 任务显示时长 = max(0, 本会话前累计基数 + 本会话有效时长)；文件时长不随之改变。
  return <>{clockMs(taskDisplayDurationMs(taskElapsedBaseMs, sessionMs))}</>;
}

function RecordingUsageRows({ sessionId }: { sessionId: string }) {
  const { t } = useTranslation();
  const [usage, setUsage] = useState<RecordingUsage | null>(null);

  useEffect(() => {
    setUsage(null);
    if (!isTauri()) return;
    let alive = true;
    const load = () => {
      void recordingUsage(sessionId)
        .then((next) => {
          if (alive) setUsage(next);
        })
        .catch(() => undefined);
    };
    load();
    const stopPolling = pollWhileVisible(load, 3000, onWindowVisibility);
    return () => {
      alive = false;
      stopPolling();
    };
  }, [sessionId]);

  return (
    <div className="flex items-center gap-2 border-t border-rec/15 px-3 py-2 text-caption">
      <span className="shrink-0 text-faint">{t("monitor.written")}</span>
      <span className="tnum text-ink-soft">{usage ? size(usage.bytes) : "—"}</span>
      <span className="ml-auto shrink-0 text-faint">{t("monitor.diskFree")}</span>
      <span className="tnum text-ink-soft">{usage ? size(usage.diskFree) : "—"}</span>
    </div>
  );
}

/** 监控排期：独立轮询，避免 1s 一次的状态更新带动整个监控表。*/
function MonitorDiagnostics({
  roomId,
  roomLabel,
  lastCheckedAt,
  error,
  specEntry,
  targetQualityEntry,
  reportLines,
  onCopy,
}: {
  roomId: string;
  roomLabel: string;
  lastCheckedAt: number | null;
  error: string | null;
  specEntry?: { label: string; value: string } | null;
  targetQualityEntry?: { label: string; value: string } | null;
  reportLines?: readonly string[] | null;
  onCopy: (text: string) => void;
}) {
  const { t } = useTranslation();
  const [status, setStatus] = useState<MonitorStatus | null>(null);

  useEffect(() => {
    setStatus(null);
    if (!isTauri()) return;
    let alive = true;
    const load = () => {
      void monitorStatus(roomId)
        .then((next) => {
          if (alive) setStatus(next);
        })
        .catch(() => undefined);
    };
    load();
    const stopPolling = pollWhileVisible(load, 1000, onWindowVisibility);
    return () => {
      alive = false;
      stopPolling();
    };
  }, [roomId]);

  const nextCheck = status
    ? status.inflight
      ? t("monitor.checking")
      : t("monitor.inSeconds", { n: Math.max(0, status.nextCheckInSecs) })
    : "—";
  const outcome = status?.lastOutcome
    ? t("monitor.outcome." + status.lastOutcome, { defaultValue: status.lastOutcome })
    : "—";
  // 先整体去除堆栈，再逐行解释平台错误，保留追加的标题检查结果。
  const safeError = error
    ? sanitizeDisplayText(error)
        .split("\n")
        .map((line) => describeError(line, { t: (key, params) => params ? t(key, params) : t(key) }))
        .join("\n")
    : null;
  const period = soopPeriodText(status, t);
  const diagnosis = appendMonitorDiagnostics(
    [
      roomLabel,
      `${t("monitor.lastChecked")}: ${lastCheckedAt ? new Date(lastCheckedAt * 1000).toLocaleString() : "—"}`,
      `${t("monitor.nextCheck")}: ${nextCheck}`,
      ...(period ? [period] : []),
      `${t("monitor.failures")}: ${status?.errorCount ?? 0}`,
      `${t("monitor.lastError")}: ${safeError ?? "—"}`,
    ],
    {
      specEntry,
      targetQualityEntry,
      reportLabel: t("recordingReport.title"),
      reportLines,
    },
  );

  return (
    <>
      {period && <div className="border-t border-line px-3 py-2 text-caption text-muted">{period}</div>}
      <div className="flex items-center gap-3 border-t border-line px-3 py-2">
        <span className="shrink-0 text-caption text-faint">{t("monitor.nextCheck")}</span>
        <span className="min-w-0 flex-1 truncate text-right text-body text-ink-soft">{nextCheck}</span>
      </div>
      <div className="flex items-center gap-3 border-t border-line px-3 py-2">
        <span className="shrink-0 text-caption text-faint">{t("monitor.failures")}</span>
        <span className="min-w-0 flex-1 truncate text-right text-body text-ink-soft">
          {status ? status.errorCount : "—"}
          {status?.backoff ? <span className="ml-2 text-warn">{t("monitor.backoff")}</span> : null}
        </span>
      </div>
      <div className="flex items-center gap-3 border-t border-line px-3 py-2">
        <span className="shrink-0 text-caption text-faint">{t("monitor.lastOutcome")}</span>
        <span className="min-w-0 flex-1 truncate text-right text-body text-ink-soft">{outcome}</span>
      </div>
      {safeError ? (
        <div className="flex items-start gap-2 border-t border-line px-3 py-2">
          <span className="shrink-0 pt-0.5 text-caption text-faint">{t("monitor.lastError")}</span>
          <span
            className="line-clamp-2 min-w-0 flex-1 break-words text-right text-caption leading-4 text-warn"
            title={safeError}
          >
            {safeError}
          </span>
          <button
            type="button"
            onClick={() => onCopy(safeError)}
            aria-label={t("common.copy")}
            title={t("common.copy")}
            className="focus-ring flex h-6 w-6 shrink-0 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink"
          >
            <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
              <rect x="5.2" y="5.2" width="8.3" height="8.3" rx="1.4" />
              <path d="M10.8 5.2V3.8a1.4 1.4 0 0 0-1.4-1.4H3.8a1.4 1.4 0 0 0-1.4 1.4v5.6a1.4 1.4 0 0 0 1.4 1.4h1.4" />
            </svg>
          </button>
        </div>
      ) : null}
      <div className="flex justify-end border-t border-line px-3 py-2">
        <button
          type="button"
          onClick={() => onCopy(diagnosis)}
          className="focus-ring rounded-ctl px-1.5 py-0.5 text-caption text-accent-text transition-colors hover:bg-accent-soft"
        >
          {t("monitor.copyDiagnostics")}
        </button>
      </div>
    </>
  );
}

function formatWhen(seconds: number): string {
  // DB 里 room.removed_at 是 Unix 秒，不是毫秒。
  return new Date(seconds * 1000).toLocaleDateString();
}

function size(bytes: number): string {
  if (!bytes) return "—";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return (unit === 0 ? String(Math.round(value)) : value.toFixed(1)) + " " + units[unit];
}

function hhmm(seconds: number, showSeconds = false): string {
  if (!seconds) return "—";
  const date = new Date(seconds * 1000);
  return pad(date.getHours()) + ":" + pad(date.getMinutes()) + (showSeconds ? ":" + pad(date.getSeconds()) : "");
}

type SortKey = "live" | "record";

/** 最近录制列只放得下 5 个字：今天给时分，更早给月日。*/
function recent(seconds: number): string {
  if (!seconds) return "—";
  const date = new Date(seconds * 1000);
  const now = new Date();
  const sameDay =
    date.getFullYear() === now.getFullYear() &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate();
  return sameDay ? hhmm(seconds) : pad(date.getMonth() + 1) + "-" + pad(date.getDate());
}

/** 最近检查时间用相对时间；Intl 自带「刚刚 / 12 秒前」等本地化。*/
function timeAgo(seconds: number, locale: string): string {
  if (!seconds) return "—";
  const formatter = new Intl.RelativeTimeFormat(locale === "en-US" ? "en-US" : "zh-CN", {
    numeric: "auto",
  });
  const diff = Math.round(seconds - Date.now() / 1000);
  const abs = Math.abs(diff);
  if (abs < 60) return formatter.format(diff, "second");
  if (abs < 3600) return formatter.format(Math.round(diff / 60), "minute");
  if (abs < 86400) return formatter.format(Math.round(diff / 3600), "hour");
  return formatter.format(Math.round(diff / 86400), "day");
}

/** 逗号分隔的本地标签；列表筛选与抽屉共用同一套解析。*/
function compactNumber(value: number, locale: string): string {
  if (!value) return "—";
  return new Intl.NumberFormat(locale === "en-US" ? "en-US" : "zh-CN", {
    notation: "compact",
    maximumFractionDigits: 1,
  }).format(value);
}

/**
 * 新图预加载成功后再替换 src：平台封面/头像地址一变就直接换 src，
 * webview 会先清掉旧图再加载，列表看起来像闪了一下。
 * 远端地址只交给 platformImage 解析，预加载和 img 都只使用返回的本机地址或占位。
 */
function StableImage({
  platform,
  url,
  className,
  style,
  onError,
  placeholder,
}: {
  platform: string;
  url: string;
  onError?: () => void;
  className?: string;
  style?: CSSProperties;
  placeholder?: ReactNode;
}) {
  const resolved = usePlatformImage(platform, url);
  const [shown, setShown] = useState<{ platform: string; url: string; src: string } | null>(null);
  const onErrorRef = useRef(onError);
  onErrorRef.current = onError;
  // 平台、远端地址或路由签发版本变化后旧地址立即失效，不再作为 src 展示。
  const currentShown =
    shown && shown.platform === platform && shown.url === url && shown.src === resolved
      ? shown.src
      : null;
  useEffect(() => {
    if (!resolved) return;
    let cancelled = false;
    const onError = onErrorRef.current;
    const image = new Image();
    image.referrerPolicy = "no-referrer";
    image.onload = () => {
      if (!cancelled) setShown({ platform, url, src: resolved });
    };
    // 新地址失败时保留旧图，并通知调用方把失败地址换掉（双图都失败时退回首字母占位）。
    image.onerror = () => {
      if (!cancelled) onError?.();
    };
    image.src = resolved;
    return () => {
      cancelled = true;
    };
  }, [platform, url, resolved]);
  if (!currentShown) {
    return <>{placeholder ?? <span className={className} style={style} aria-hidden />}</>;
  }
  const shownSrc = currentShown;
  return (
    <img
      src={shownSrc}
      onError={() => {
        setShown((current) => (current && current.src === shownSrc ? null : current));
        onErrorRef.current?.();
      }}
      alt=""
      referrerPolicy="no-referrer"
      loading="lazy"
      decoding="async"
      className={className}
      style={style}
    />
  );
}

function AvatarFallback({ room, size: px }: { room: RoomView["room"]; size: number }) {
  return (
    <span
      className="flex shrink-0 items-center justify-center rounded-full text-caption font-semibold text-white"
      style={{ width: px, height: px, backgroundColor: PLATFORM_DOT[room.platform] ?? "#8a8f98" }}
    >
      {(room.hostName || room.roomKey || "?").slice(0, 1).toUpperCase()}
    </span>
  );
}

/** 头像：没有 avatarUrl 时用平台色 + 首字母占位。*/
function Avatar({ room, size: px }: { room: RoomView["room"]; size: number }) {
  const src = room.avatarUrl;
  const [failedAvatar, setFailedAvatar] = useState<string | null>(null);
  return src && src !== failedAvatar ? (
    <StableImage
      platform={room.platform}
      url={src}
      onError={() => setFailedAvatar(src)}
      className="shrink-0 rounded-full bg-raised object-cover"
      style={{ width: px, height: px }}
      placeholder={<AvatarFallback room={room} size={px} />}
    />
  ) : (
    <AvatarFallback room={room} size={px} />
  );
}

function Thumb({
  room,
  recording,
  lastAt,
  locale,
}: {
  room: RoomView["room"];
  recording: boolean;
  lastAt: number | null;
  locale: string;
}) {
  const [failedUrls, setFailedUrls] = useState<string[]>([]);
  const candidates = [room.coverUrl, room.avatarUrl].filter(
    (u): u is string => typeof u === "string" && u.length > 0 && !failedUrls.includes(u),
  );
  const src = candidates[0] ?? null;
  const footer = room.isLive ? compactNumber(room.online ?? 0, locale) : lastAt ? recent(lastAt) : "";
  return (
    <div className="relative h-full w-full overflow-hidden rounded-badge bg-raised">
      {src ? (
        <StableImage
          platform={room.platform}
          url={src}
          onError={() => setFailedUrls((prev) => (prev.includes(src) ? prev : [...prev, src]))}
          className="h-full w-full object-cover"
          placeholder={
            <div className="flex h-full w-full items-center justify-center text-heading font-semibold text-faint">
              {room.hostName.slice(0, 1) || "?"}
            </div>
          }
        />
      ) : (
        <div className="flex h-full w-full items-center justify-center text-heading font-semibold text-faint">
          {room.hostName.slice(0, 1) || "?"}
        </div>
      )}
      {recording || room.isLive ? (
        <span className="media-caption absolute inset-x-0 top-0 bg-gradient-to-b from-black/75 via-black/45 to-transparent px-1.5 pt-1 pb-3 text-micro font-semibold leading-3">
          {recording ? "REC" : "LIVE"}
        </span>
      ) : null}
      {footer ? (
        <div className="media-caption tnum absolute inset-x-0 bottom-0 truncate bg-gradient-to-t from-black/75 via-black/30 to-transparent px-1.5 pb-[3px] pt-2 text-meta font-medium leading-[13px]">
          {footer}
        </div>
      ) : null}
    </div>
  );
}

/** 可排序表头：一次升序、再点降序、第三次取消。*/
function SortHead({
  label,
  active,
  dir,
  onClick,
}: {
  label: string;
  active: boolean;
  dir: "asc" | "desc";
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={cx(
        "group focus-ring -mx-0.5 inline-flex items-center gap-1 rounded-ctl px-0.5 py-0.5 text-left transition-colors hover:text-ink-soft",
        active ? "text-ink" : "",
      )}
    >
      {label}
      <svg
        width="8"
        height="8"
        viewBox="0 0 12 12"
        fill="none"
        stroke="currentColor"
        strokeWidth="1.5"
        aria-hidden
        className={cx(
          "transition-opacity",
          active ? "opacity-90" : "opacity-0 group-hover:opacity-40",
          dir === "desc" ? "rotate-180" : "",
        )}
      >
        <path d="M2.5 7.5 6 4 9.5 7.5" strokeLinecap="round" strokeLinejoin="round" />
      </svg>
    </button>
  );
}

export default function MonitorPage({
  seed,
  onSeedApplied,
  onOpenWatch,
  onOpenRoomFiles,
  onOpenTasks,
}: {
  seed?: { roomId: string; nonce: number } | null;
  onSeedApplied?: () => void;
  onOpenWatch?: (roomIds?: string[], kind?: LayoutKind) => void;
  onOpenRoomFiles?: (room: RoomRecord) => void;
  onOpenTasks?: (roomId: string) => void;
}) {
  const { t, i18n } = useTranslation();
  const locale = i18n.resolvedLanguage === "en-US" ? "en-US" : "zh-CN";
  const timeWidth = locale === "en-US" ? "144px" : "128px";
  const actionsWidth = locale === "en-US" ? "184px" : "166px";
  const gridStyle = {
    gridTemplateColumns: `124px ${STATUS_COLUMNS[locale]} 54px minmax(0,1fr) repeat(2, ${RULE_WIDTH}) ${QUALITY_WIDTH} ${timeWidth} ${actionsWidth}`,
    columnGap: COLUMN_GAP,
  };

  const [views, setViews] = useState<RoomView[]>([]);
  // 事件回调里要读当前列表，不能依赖闭包里的旧 views。
  const [roomSync] = useState(() => new RoomViewSync());
  // 行级渲染缓存：键是房间 id，签名不变就复用上一次的 React 元素。
  const rowCache = useRef(new Map<string, { sig: string; node: ReactNode }>());
  const [drawerSummary, setDrawerSummary] = useState<SessionSummary | null>(null);
  const [loaded, setLoaded] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const reloadTimer = useRef<number | null>(null);
  const loadInFlight = useRef(false);
  const loadQueued = useRef(false);

  const [queryInput, setQueryInput] = useState("");
  const [query, setQuery] = useState("");
  const [platform, setPlatform] = useState("all");
  const [tag, setTag] = useState("all");
  const [sort, setSort] = useState<{ key: SortKey; dir: "asc" | "desc" } | null>(null);
  const [onlyRecording, setOnlyRecording] = useState(false);
  const [addOpen, setAddOpen] = useState(false);
  const [importOpen, setImportOpen] = useState(false);
  const [pendingPool, setPendingPool] = useState<DouyinFollow[]>([]);
  const [poolOpen, setPoolOpen] = useState(false);
  const [removed, setRemoved] = useState<RemovedRoom[]>([]);
  const [removedOpen, setRemovedOpen] = useState(false);
  const [removedBusy, setRemovedBusy] = useState<Set<string>>(() => new Set());
  const [busyMap, setBusyMap] = useState<Record<string, "watch" | "record" | "busy">>({});
  const busyRef = useRef<Record<string, "watch" | "record" | "busy">>({});
  const setRoomBusy = useCallback((id: string, action: "watch" | "record" | "busy" | null) => {
    const next = { ...busyRef.current };
    if (action) next[id] = action;
    else delete next[id];
    busyRef.current = next;
    setBusyMap(next);
  }, []);
  const notify = useNotify();
  // rooms://changed 可能连续触发；后台加载失败只提示一次。
  const loadErrorShown = useRef(false);
  // 房间下播后把它从多选里摘掉，避免带着离线房间进分屏。
  useEffect(() => {
    setPicked((prev) => {
      const live = new Set(views.filter((view) => view.room.isLive).map((view) => view.room.id));
      const next = new Set([...prev].filter((id) => live.has(id)));
      return next.size === prev.size ? prev : next;
    });
  }, [views]);

  // 详情是「详情与设置」抽屉，默认不展开；点行不再自动打开。
  const [selectedId, setSelectedId] = useState<string | null>(null);
  // 同一个抽屉既展示录制详情，也承载面板设置；点画质时直接滚到设置节。
  const settingsSectionRef = useRef<HTMLHeadingElement | null>(null);
  const pendingSettingsScroll = useRef<string | null>(null);
  // 任务中心的「打开直播间」跳过来时直接展开该房间详情。
  useEffect(() => {
    if (!seed) return;
    pendingSettingsScroll.current = null;
    setSelectedId(seed.roomId);
    onSeedApplied?.();
    // 只响应新的跳转请求；回调换引用不应重新打开抽屉。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [seed?.nonce]);
  const selectedIdRef = useRef<string | null>(null);
  selectedIdRef.current = selectedId;
  const hasSelectedRoom = selectedId !== null && views.some((view) => view.room.id === selectedId);
  const drawerRef = useRef<HTMLElement | null>(null);
  // 分屏观看多选：勾在缩略图右上角，最多 4 个在播房间。
  const [picked, setPicked] = useState<Set<string>>(() => new Set());
  const pickedRef = useRef(picked);
  pickedRef.current = picked;
  // 跳转目标可能已被删除：等列表首次加载完成后再校验，避免首屏 views 为空时误清。
  useEffect(() => {
    if (!loaded || loadFailed || !selectedId || hasSelectedRoom) return;
    pendingSettingsScroll.current = null;
    setSelectedId(null);
    setDrawerSummary(null);
  }, [loaded, loadFailed, selectedId, hasSelectedRoom]);
  useEffect(() => {
    if (!selectedId || !hasSelectedRoom) return;
    const onKey = (event: KeyboardEvent) => {
      if (layerHandlesKey(event, drawerRef.current)) return;
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        pendingSettingsScroll.current = null;
        setSelectedId(null);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [selectedId, hasSelectedRoom]);
  // 点画质打开抽屉后，等内容挂载再滚到「面板设置」，避免弹窗先停在顶部。
  useEffect(() => {
    if (!selectedId || pendingSettingsScroll.current !== selectedId) return;
    const frame = window.requestAnimationFrame(() => {
      pendingSettingsScroll.current = null;
      settingsSectionRef.current?.scrollIntoView({ block: "start", behavior: "smooth" });
    });
    return () => window.cancelAnimationFrame(frame);
  }, [selectedId]);

  const [recordOptions, setRecordOptions] = useState<StreamOptionsSnapshot | null>(null);
  const [viewOptions, setViewOptions] = useState<StreamOptionsSnapshot | null>(null);
  // SOOP 的同高档无法从编号还原名称。仅复用同场目录中的标签，线路和权限始终重新查询。
  const [soopCatalog, setSoopCatalog] = useState<Partial<Record<"record" | "view",
    Pick<StreamOptionsSnapshot, "roomId" | "sceneKey" | "qualities">>>>({});
  const [recordOptionsLoad, setRecordOptionsLoad] = useState<LineLoadState>("idle");
  const [lineBusy, setLineBusy] = useState(false);
  const recordOptionsRequest = useRef(0);
  const viewOptionsRequest = useRef(0);
  const [recordSettings, setRecordSettings] = useState<RecordMenuSettings | null>(null);
  const recordSettingsRef = useRef<RecordMenuSettings | null>(null);
  const recordOptionsRef = useRef<StreamOptionsSnapshot | null>(null);
  const viewOptionsRef = useRef<StreamOptionsSnapshot | null>(null);
  recordOptionsRef.current = recordOptions;
  viewOptionsRef.current = viewOptions;
  const previousRoomSignature = useRef("");
  const previousSettingsSignature = useRef("");
  const settingsRequest = useRef(0);
  const retryRecording = useRef<string | null>(null);
  const [loginRoom, setLoginRoom] = useState<RoomRecord | null>(null);
  const [passwordRoom, setPasswordRoom] = useState<RoomRecord | null>(null);
  const [removeDone, setRemoveDone] = useState(false);

  const fetchRecordSettings = useCallback(async (): Promise<RecordMenuSettings | null> => {
    if (!isTauri()) return recordSettingsRef.current;
    const serial = ++settingsRequest.current;
    try {
      const settings = await settingsGet();
      if (settingsRequest.current !== serial) return recordSettingsRef.current;
      const next: RecordMenuSettings = {
        defaultRecordQn: settings.defaultRecordQn,
        recordCodec: settings.recordCodec,
        recordSourceFormat: settings.recordSourceFormat,
        splitMaxDurationSec: settings.splitMaxDurationSec,
        splitMaxSizeMb: settings.splitMaxSizeMb,
      };
      const nextSignature = recordSettingsSignature(next);
      const previousSignature = previousSettingsSignature.current;
      previousSettingsSignature.current = nextSignature;
      if (previousSignature && previousSignature !== nextSignature) {
        // 编码/源格式/默认档位已变化：旧预览立即作废，本次调用者会用新值重新请求。
        setRecordOptions(null);
        setRecordOptionsLoad("idle");
      }
      recordSettingsRef.current = next;
      setRecordSettings(next);
      return next;
    } catch {
      return recordSettingsRef.current;
    }
  }, []);

  useEffect(() => {
    void fetchRecordSettings();
  }, [fetchRecordSettings]);

  // 同房间可能在停录和后台收尾时连续刷新，忽略先发后到的旧统计。
  const summaryRequest = useRef(0);
  const loadDrawerSummary = useCallback(async (roomId: string) => {
    const request = ++summaryRequest.current;
    if (!isTauri()) {
      setDrawerSummary(null);
      return;
    }
    try {
      const summary = await sessionSummary(roomId);
      if (request === summaryRequest.current && selectedIdRef.current === roomId) setDrawerSummary(summary);
    } catch (err) {
      if (request === summaryRequest.current && selectedIdRef.current === roomId && !isProxyError(err)) notify.error(err);
    }
  }, [notify]);

  const refreshPendingPool = useCallback(async () => {
    if (!isTauri()) {
      setPendingPool([]);
      return;
    }
    try {
      setPendingPool(await douyinPoolList());
    } catch {
      // 待首播关注入口只做轻量提示；刷新失败不打断主列表加载。
    }
  }, []);

  // 单飞：同一时刻只有一条 rooms_list 在路上；期间的刷新请求合并成一次尾随刷新。
  const load = useCallback(async () => {
    if (!isTauri()) {
      setPendingPool([]);
      setLoaded(true);
      return;
    }
    if (loadInFlight.current) {
      loadQueued.current = true;
      return;
    }
    loadInFlight.current = true;
    try {
      do {
        loadQueued.current = false;
        try {
          await roomSync.refresh(roomsList);
          const next = roomSync.current;
          setViews(next);
          // 房间被移除后别再留着它的行缓存。
          for (const id of rowCache.current.keys()) {
            if (!next.some((view) => view.room.id === id)) rowCache.current.delete(id);
          }
          setRemoved(await removedRooms());
          await refreshPendingPool();
          loadErrorShown.current = false;
          setLoadFailed(false);
        } catch (err) {
          setLoadFailed(true);
          if (!loadErrorShown.current) {
            loadErrorShown.current = true;
            notify.error(err);
          }
        }
      } while (loadQueued.current);
    } finally {
      loadInFlight.current = false;
      setLoaded(true);
    }
  }, [notify, refreshPendingPool, roomSync]);

  const retryLoad = () => {
    setLoadFailed(false);
    setLoaded(false);
    void load();
  };

  // rooms://changed 会成串到达：200ms 合并；load 自身负责单飞与尾随刷新。
  const requestReload = useCallback(() => {
    if (reloadTimer.current) window.clearTimeout(reloadTimer.current);
    reloadTimer.current = window.setTimeout(() => {
      reloadTimer.current = null;
      void load();
    }, 200);
  }, [load]);

  useEffect(() => {
    if (!isTauri()) {
      setLoaded(true);
      return;
    }
    let unlistenAll: (() => void) | undefined;
    let unlistenOne: (() => void) | undefined;
    let alive = true;
    onRoomsChanged(() => {
      requestReload();
      void refreshPendingPool();
    })
      .then((fn) => {
        if (alive) unlistenAll = fn;
        else fn();
      })
      .catch(() => undefined);
    const ready = onRoomChanged((view) => {
      if (!alive) return;
      const next = roomSync.patch(view);
      if (!next) {
        // 列表里还没有这个房间（例如刚导入）：退回一次全量刷新。
        requestReload();
        return;
      }
      setViews(next);
    })
      .then((fn) => {
        if (alive) unlistenOne = fn;
        else fn();
      })
      .catch(() => undefined);
    // 首个快照也可能读到尚未确认的标题，先等单房间订阅生效。
    void ready.then(() => { if (alive) void load(); });
    return () => {
      alive = false;
      if (reloadTimer.current) window.clearTimeout(reloadTimer.current);
      if (unlistenAll) unlistenAll();
      if (unlistenOne) unlistenOne();
    };
  }, [load, requestReload, refreshPendingPool, roomSync]);

  useLayoutEffect(() => {
    setRecordOptions(null);
    setViewOptions(null);
    setRecordOptionsLoad("idle");
    setLineBusy(false);
    recordOptionsRequest.current += 1;
    viewOptionsRequest.current += 1;
    return () => {
      recordOptionsRequest.current += 1;
      viewOptionsRequest.current += 1;
    };
  }, [selectedId]);

  useEffect(() => {
    setRemoveDone(false);
    setDrawerSummary(null);
  }, [selectedId]);

  useEffect(() => {
    const timer = window.setTimeout(() => setQuery(queryInput.trim()), 120);
    return () => window.clearTimeout(timer);
  }, [queryInput]);

  const changeQuery = (next: string) => {
    setQueryInput(next);
    if (!next) setQuery("");
  };

  const collator = useMemo(
    () => new Intl.Collator(locale, { numeric: true }),
    [locale],
  );

  const counts = useMemo(() => {
    const map: Record<string, number> = { all: views.length };
    for (const view of views) map[view.room.platform] = (map[view.room.platform] ?? 0) + 1;
    return map;
  }, [views]);
  const recordingCount = useMemo(() => views.filter((view) => view.recording).length, [views]);

  // 标签筛选：按出现次数倒序，同次数按名称；选项里保留计数。
  const tagOptions = useMemo(() => {
    const countsByTag = new Map<string, number>();
    for (const view of views) {
      for (const value of parseTags(view.room.tags)) {
        countsByTag.set(value, (countsByTag.get(value) ?? 0) + 1);
      }
    }
    return [...countsByTag.entries()]
      .sort((a, b) => b[1] - a[1] || collator.compare(a[0], b[0]))
      .map(([value, count]) => ({ value, label: value, count }));
  }, [views, collator]);

  const lastByRoom = useMemo(() => {
    const map = new Map<string, { id: string; startedAt: number; durationMs: number }>();
    for (const view of views) {
      const room = view.room;
      if (room.lastSessionId !== null && room.lastSessionStartedAt !== null) {
        map.set(room.id, {
          id: room.lastSessionId,
          startedAt: room.lastSessionStartedAt,
          durationMs: room.lastSessionDurationMs,
        });
      }
    }
    return map;
  }, [views]);

  const shown = useMemo(() => {
    const needle = query.trim().toLowerCase();
    const list = views.filter((view) => {
      if (platform !== "all" && view.room.platform !== platform) return false;
      if (tag !== "all" && !parseTags(view.room.tags).includes(tag)) return false;
      if (onlyRecording && !view.recording) return false;
      if (!needle) return true;
      return [
        confirmedRoomTitle(view),
        view.room.hostName,
        view.room.roomKey,
        view.room.note,
        view.room.tags,
        view.room.areaName ?? "",
        view.room.canonicalUrl,
        t("platformName." + view.room.platform, { defaultValue: view.room.platform }),
        PLATFORM_ALIASES[view.room.platform] ?? "",
      ]
        .join(" ")
        .toLowerCase()
        .includes(needle);
    });
    // 默认按主播名称（中文按拼音、数字按数值）；点表头再叠加状态排序。
    const label = (view: RoomView) =>
      view.room.hostName || confirmedRoomTitle(view) || view.room.roomKey;
    const byName = (a: RoomView, b: RoomView) => collator.compare(label(a), label(b));
    if (!sort) return list.sort(byName);
    const rank = (view: RoomView) =>
      sort.key === "live" ? (view.room.isLive ? 1 : 0) : view.recording ? 1 : 0;
    return list.sort((a, b) => {
      const diff = rank(b) - rank(a);
      return (sort.dir === "asc" ? diff : -diff) || byName(a, b);
    });
  }, [views, query, platform, tag, onlyRecording, sort, collator, t]);

  // 分屏入口：顺序沿用当前表格顺序（筛选 + 排序），余下的按房间列表补齐。
  const pickedIds = useMemo(() => {
    const ordered = shown.map((view) => view.room.id).filter((id) => picked.has(id));
    for (const view of views) {
      if (picked.has(view.room.id) && !ordered.includes(view.room.id)) ordered.push(view.room.id);
    }
    return ordered.slice(0, 4);
  }, [shown, views, picked]);

  // 按选中数量给出可选版式：1 单画面、2 左右/上下、3 上大下二/左大右二、4 田字。
  const splitModes: { kind: LayoutKind; label: string }[] =
    pickedIds.length <= 1
      ? [{ kind: "single", label: t("monitor.modeSingle") }]
      : pickedIds.length === 2
        ? [
            { kind: "row", label: t("monitor.modeRow") },
            { kind: "col", label: t("monitor.modeCol") },
          ]
        : pickedIds.length === 3
          ? [
              { kind: "top", label: t("monitor.modeTop") },
              { kind: "left", label: t("monitor.modeLeft") },
            ]
          : [{ kind: "quad", label: t("monitor.modeQuad") }];

  /** 点一次升序（在线/录制中优先），再点降序，第三次取消。*/
  const toggleSort = (key: SortKey) =>
    setSort((prev) =>
      prev?.key !== key ? { key, dir: "asc" } : prev.dir === "asc" ? { key, dir: "desc" } : null,
    );

  const selected = useMemo(() => views.find((view) => view.room.id === selectedId) ?? null, [views, selectedId]);
  const drawerOpen = Boolean(selectedId && selected);
  // 列表与详情共享同一份批量按需加载结果；仅在对应组/当前会话报告变化事件到达时局部刷新。
  const reportIds = useMemo(() => {
    const ids = shown.map((view) => monitorReportIdForView(view));
    if (selected) ids.push(monitorReportIdForView(selected));
    return ids;
  }, [shown, selected]);
  const expandReportEventIds = useCallback(
    (changedId: string) => {
      const targets = selected ? [...shown, selected] : shown;
      return expandMonitorReportChangedIds(changedId, targets);
    },
    [shown, selected],
  );
  const reportsById = useRecordingReports(reportIds, {
    expandChangedIds: expandReportEventIds,
  });
  const lastSessionId = selected?.room.lastSessionId;
  const lastSessionStatus = selected?.room.lastSessionStatus;
  const lastSessionDurationMs = selected?.room.lastSessionDurationMs;
  useEffect(() => {
    if (!selectedId || !hasSelectedRoom || !isTauri()) return;
    void loadDrawerSummary(selectedId);
  }, [selectedId, hasSelectedRoom, lastSessionId, lastSessionStatus, lastSessionDurationMs, loadDrawerSummary]);

  // 修改房间设置、换场或录制会话变化后作废旧预览；下次展开菜单时按新值重算。
  const selectedRoomSignature = selected
    ? `${roomSceneKey(selected)}|${selected.room.recordQn}|${selected.room.viewQn}|${selected.room.recordLine ?? ""}`
    : "";
  useEffect(() => {
    const previous = previousRoomSignature.current;
    previousRoomSignature.current = selectedRoomSignature;
    if (!previous || previous === selectedRoomSignature) return;
    setRecordOptions(null);
    setViewOptions(null);
    setRecordOptionsLoad("idle");
    setLineBusy(false);
    recordOptionsRequest.current += 1;
    viewOptionsRequest.current += 1;
  }, [selectedRoomSignature]);

  // 全局设置变化由 fetchRecordSettings 在重新读取时对比并作废旧预览；不入 effect，
  // 避免同一轮刷新自己取消刚发起的请求。
  // 详情抽屉是模态对话框：焦点限制在抽屉内，关闭后把焦点还给打开它的行内按钮。
  useEffect(() => {
    if (!drawerOpen) return;
    const panel = drawerRef.current;
    if (!panel) return;
    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const release = activateFocusTrap(panel);
    panel.focus({ preventScroll: true });
    return () => {
      release();
      if (previous?.isConnected && !panel.contains(previous)) {
        window.requestAnimationFrame(() => {
          if (previous.isConnected) previous.focus({ preventScroll: true });
        });
      }
    };
  }, [drawerOpen]);
  const recordedLabel =
    drawerSummary && (drawerSummary.total > 0 || drawerSummary.fileCount > 0)
      ? [size(drawerSummary.totalBytes), t("monitor.sessionCount", { n: drawerSummary.total }),
          t("monitor.videoFileCount", { n: drawerSummary.fileCount })].join(" · ")
      : "—";

  const run = useCallback(
    async (id: string, action: () => Promise<unknown>, kind: "record" | null = null) => {
      if (busyRef.current[id]) return false;
      setRoomBusy(id, kind ?? "busy");
      try {
        await action();
        await load();
        if (selectedIdRef.current === id) await loadDrawerSummary(id);
        return true;
      } catch (err) {
        if (!isProxyError(err)) notify.error(err);
        return false;
      } finally {
        setRoomBusy(id, null);
      }
    },
    [load, loadDrawerSummary, notify, setRoomBusy],
  );

  const openWatch = useCallback(
    async (roomId: string) => {
      if (busyRef.current[roomId]) return;
      setRoomBusy(roomId, "watch");
      try {
        await viewOpen(roomId);
        onOpenWatch?.();
      } catch (err) {
        if (!isProxyError(err)) notify.error(err);
      } finally {
        setRoomBusy(roomId, null);
      }
    },
    [notify, onOpenWatch, setRoomBusy],
  );

  const revealSession = async (sessionId: string) => {
    try {
      await mediaReveal(sessionId, true);
    } catch (err) {
      notify.error(err);
    }
  };

  const reveal = async (roomId: string) => {
    const last = lastByRoom.get(roomId);
    if (last) await revealSession(last.id);
  };

  const refreshRoom = (roomId: string) =>
    void run(roomId, async () => {
      await roomRefresh(roomId);
      notify.success(t("monitor.refreshed"));
    });

  const copyText = async (text: string) => {
    try {
      await navigator.clipboard.writeText(text);
      notify.success(t("common.copied"));
    } catch (err) {
      notify.error(err);
    }
  };

  const openRoomUrl = async (url: string) => {
    try {
      await openUrl(url);
    } catch (err) {
      notify.error(err);
    }
  };

  const restoreRoom = async (item: RemovedRoom) => {
    const roomId = item.room.id;
    setRemovedBusy((prev) => addBusyKey(prev, roomId));
    try {
      await roomRestore(item.room.id);
      setRemoved((prev) => {
        const next = prev.filter((one) => one.room.id !== item.room.id);
        if (next.length === 0) setRemovedOpen(false);
        return next;
      });
      notify.success(t("monitor.restored"));
      await load();
    } catch (err) {
      notify.error(err);
    } finally {
      setRemovedBusy((prev) => removeBusyKey(prev, roomId));
    }
  };

  const removeRoom = async (room: RoomView["room"]) => {
    const ok = await run(room.id, () => roomRemove(room.id));
    // 移除只隐藏房间，录像历史仍留在该房间的录制文件里，明确告知免得以为被删了。
    if (ok) notify.info(t("monitor.removedKept"));
    return ok;
  };

  const qualityLabelForQn = (
    platform: string,
    roomId: string,
    qn: number,
    mode: "record" | "view",
    sources?: {
      loaded?: { qn: number; label?: string | null } | null;
      target?: { qn: number; label?: string | null } | null;
    },
  ): string => {
    const catalog = platform === "soop" ? soopCatalog[mode] : null;
    const loaded = sources?.loaded ?? (catalog?.roomId === roomId && catalog.sceneKey === roomSceneKey(selected)
      && selected?.room.id === roomId ? catalog.qualities.find(entry => entry.qn === qn) : null);
    const resolved = resolveQualityLabel({
      roomId,
      platform,
      qn,
      mode,
      loaded: loaded
        ? { roomId, platform, qn: loaded.qn, label: loaded.label }
        : null,
      target: sources?.target
        ? { roomId, platform, qn: sources.target.qn, label: sources.target.label }
        : null,
    });
    if (resolved.kind === "label") {
      const cleaned = stripQualityMediaSuffix(resolved.label) ?? resolved.label;
      return qualityText(cleaned) || qualityPendingText();
    }
    if (resolved.kind === "auto" || resolved.kind === "highest") return t(resolved.key);
    return qualityPendingText();
  };

  const translate = (key: string, params?: Record<string, string>) =>
    params ? t(key, params) : t(key);

  const resolveLineValue = (value: string | null | undefined, items: LineOption[] | null) =>
    resolveLineChoiceValue(value, items);

  const lineLabelForSelection = (
    value: string | null | undefined,
    items: LineOption[] | null,
    loadState: LineLoadState = "idle",
  ) => {
    const saved = value?.trim() ?? "";
    if (!saved) return t("monitor.lineAuto");
    const list = items ?? [];
    const resolved = resolveLineValue(saved, list);
    const labels = formatLineOptionLabels(list, translate, lineText);
    const known = labels.get(resolved);
    if (known) return known;
    const state = resolveLineState({ savedLine: saved, loadState, lines: items });
    return t("monitor.lineSavedState", { state: t(lineStateKey(state.selection)) });
  };

  const streamOptionKey = (
    roomId: string,
    qn: number,
    recording: boolean,
    prefs: RecordMenuSettings | null,
  ) => {
    const view = roomSync.current.find((item) => item.room.id === roomId);
    const effectiveQn = recording
      ? view
        ? effectiveRecordQn(view.room, prefs)
        : qn === 0
          ? (prefs?.defaultRecordQn ?? RECORD_FOLLOW_GLOBAL_QN)
          : qn
      : qn;
    return {
      roomId,
      qn,
      effectiveQn,
      recording,
      sceneKey: roomSceneKey(view),
      codec: recording ? (prefs?.recordCodec ?? "") : "",
      sourceFormat: recording ? (prefs?.recordSourceFormat ?? "") : "",
    };
  };

  const loadOptions = async (
    roomId: string,
    qn: number,
    recording: boolean,
    force = false,
  ) => {
    if (selectedIdRef.current !== roomId) return;
    const requestRef = recording ? recordOptionsRequest : viewOptionsRequest;
    const request = ++requestRef.current;
    const isCurrent = () =>
      request === requestRef.current && selectedIdRef.current === roomId;
    if (recording) {
      setLineBusy(true);
      setRecordOptionsLoad("loading");
    }
    try {
      // 录制菜单每次都读取最新保存的编码/源格式；设置页保存后回到监控会重新取。
      const prefs = recording ? await fetchRecordSettings() : null;
      if (!isCurrent()) return;
      const key = streamOptionKey(roomId, qn, recording, prefs);
      if (!force) {
        const current = recording ? recordOptionsRef.current : viewOptionsRef.current;
        if (
          current &&
          current.roomId === key.roomId &&
          current.qn === key.qn &&
          current.effectiveQn === key.effectiveQn &&
          current.recording === key.recording &&
          current.sceneKey === key.sceneKey &&
          current.codec === key.codec &&
          current.sourceFormat === key.sourceFormat
        ) {
          if (recording) setRecordOptionsLoad("success");
          return;
        }
      }
      // 录制「跟随全局」传 null，让后端按当前全局目标解析；观看 qn=0 是平台自动档，保持显式 0。
      const next = await roomStreamOptions(
        roomId,
        recording && qn === 0 ? undefined : qn,
        recording,
      );
      if (!isCurrent()) return;
      // 请求期间切房、换场、改设置或改目标：迟到的旧回包不得落回新预览。
      const latest = streamOptionKey(
        roomId,
        qn,
        recording,
        recording ? recordSettingsRef.current : null,
      );
      if (
        latest.effectiveQn !== key.effectiveQn ||
        latest.sceneKey !== key.sceneKey ||
        latest.codec !== key.codec ||
        latest.sourceFormat !== key.sourceFormat
      ) {
        if (recording) setRecordOptionsLoad("idle");
        return;
      }
      const snapshot: StreamOptionsSnapshot = {
        ...key,
        request,
        qualities: next.qualities,
        lines: next.lines as LineOption[],
      };
      if (roomSync.current.find(view => view.room.id === roomId)?.room.platform === "soop") {
        setSoopCatalog(previous => ({
          ...previous,
          [recording ? "record" : "view"]: { roomId, sceneKey: key.sceneKey, qualities: next.qualities },
        }));
      }
      if (recording) {
        setRecordOptions(snapshot);
        setRecordOptionsLoad("success");
      } else {
        setViewOptions(snapshot);
      }
    } catch (err) {
      if (!isCurrent()) return;
      const key = streamOptionKey(
        roomId,
        qn,
        recording,
        recording ? recordSettingsRef.current : null,
      );
      const empty: StreamOptionsSnapshot = {
        ...key,
        request,
        qualities: [],
        lines: [],
      };
      if (recording) {
        setRecordOptions(null);
        if (isRoomNotLiveError(err)) {
          setRecordOptionsLoad("not-live");
        } else {
          setRecordOptionsLoad("error");
        }
      } else {
        setViewOptions(empty);
      }
      notify.error(err);
    } finally {
      if (recording && isCurrent()) setLineBusy(false);
    }
  };

  const qualityOptionsFor = (roomId: string, qn: number, mode: "record" | "view") => {
    const recording = mode === "record";
    const view = roomSync.current.find((item) => item.room.id === roomId);
    const platform = view?.room.platform ?? "";
    const target =
      recording && view?.recording
        ? { qn: view.recording.targetQn, label: view.recording.targetQuality }
        : null;
    const auto = {
      value: "0",
      label: recording ? t("monitor.qn.0") : t("watch.qn.auto"),
    };
    const highest = {
      value: String(HIGHEST_QUALITY_QN),
      label: qualityLabelForQn(platform, roomId, HIGHEST_QUALITY_QN, mode),
    };
    const snapshot = recording ? recordOptions : viewOptions;
    const key = streamOptionKey(roomId, qn, recording, recording ? recordSettings : null);
    if (
      !snapshot ||
      snapshot.roomId !== roomId ||
      snapshot.qn !== qn ||
      snapshot.effectiveQn !== key.effectiveQn ||
      snapshot.sceneKey !== key.sceneKey ||
      snapshot.codec !== key.codec ||
      snapshot.sourceFormat !== key.sourceFormat ||
      snapshot.recording !== recording
    ) {
      // 清单未到时仍显式提供最高可用；当前普通手选档位保留展示，不等同于失效项。
      const pendingOptions: SelectOption[] = [auto];
      if (qn !== 0 && qn !== HIGHEST_QUALITY_QN) {
        pendingOptions.push({
          value: String(qn),
          label: qualityLabelForQn(platform, roomId, qn, mode, { target }),
          disabled: false,
        });
      }
      return withSingleHighestQualityOption(pendingOptions, highest);
    }
    const qualityCodecNames = (quality: QualityInfo): string => {
      const raw = (
        Array.isArray(quality.codecs) && quality.codecs.length > 0
          ? quality.codecs
          : quality.codec
            ? [quality.codec]
            : []
      )
        .map((codec) => codecLabel(codec))
        .filter(Boolean);
      return [...new Set(raw)].join(" / ") || codecLabel(quality.codec) || "?";
    };
    const options = snapshot.qualities
      .filter((quality) => quality.qn !== 0 && quality.qn !== HIGHEST_QUALITY_QN)
      .map((quality) => {
        const supported = qualityCodecSupported(quality, mode === "record");
        const unavailableLabel =
          quality.unavailableReason === "permission"
            ? t("watch.playback.permission")
            : t("watch.qualityUnavailable");
        return {
          value: String(quality.qn),
          label:
            qualityLabelForQn(platform, roomId, quality.qn, mode, { loaded: quality, target }),
          hint: !quality.available
            ? unavailableQualityHint(quality.label, quality.hint, unavailableLabel)
            : !supported
              ? mode === "view"
                ? t("watch.qualityCodecUnsupported", { codec: qualityCodecNames(quality) })
                : t("monitor.recordingCodecUnsupported", { codec: qualityCodecNames(quality) })
              : (qualityText(quality.hint) || undefined),
          disabled: !quality.available || !supported,
        };
      });
    if (
      qn !== 0 &&
      qn !== HIGHEST_QUALITY_QN &&
      !options.some((option) => option.value === String(qn))
    ) {
      options.unshift({
        value: String(qn),
        label: qualityLabelForQn(platform, roomId, qn, mode, { target }),
        hint: undefined,
        // 明确缺失的普通档位保留为禁用项；最高可用始终单独提供。
        disabled: true,
      });
    }
    return withSingleHighestQualityOption([auto, ...options], highest);
  };

  const lineEstimateHint = (line: LineOption): string => {
    const pendingValue = t("monitor.pendingValue");
    if (line.unavailableReason) {
      return t("monitor.lineUnavailableReason." + line.unavailableReason, {
        defaultValue: t("monitor.lineUnrecordable"),
      });
    }
    const rawQuality = (line.quality ?? "").trim();
    const cleanedQuality = stripQualityMediaSuffix(rawQuality) ?? rawQuality;
    const labelQuality = usableQualityName(cleanedQuality);
    const codec = (line.codec ?? "").trim();
    const format = (line.sourceFormat ?? "").trim();
    if (lineEstimateHasDetails({ labelQuality, codec, format })) {
      const summary = [
        labelQuality ? qualityText(labelQuality) : pendingValue,
        codec ? recordingCodecLabel(codec) : pendingValue,
        format ? sourceFormatLabel(format) : pendingValue,
      ].join(" · ");
      return t("monitor.lineEstimate", { value: summary });
    }
    return t("monitor.lineQualityPending");
  };

  const lineOptionsFor = (
    savedLine: string | null,
    items: LineOption[] | null,
    loadState: LineLoadState = "idle",
    autoHint?: string,
  ): SelectOption[] => {
    const list = items ?? [];
    const savedCodec = recordSettings
      ? preferenceCodecLabel(recordSettings.recordCodec, t("settings.codecAuto"))
      : "";
    const savedFormat = recordSettings
      ? preferenceFormatLabel(recordSettings.recordSourceFormat, t("settings.formatAuto"))
      : "";
    const opts: SelectOption[] = [
      {
        value: "",
        label: t("monitor.lineAuto"),
        hint: autoHint ?? (savedCodec && savedFormat
          ? t("monitor.lineAutoHint", { codec: savedCodec, format: savedFormat })
          : undefined),
      },
    ];
    const labels = formatLineOptionLabels(list, translate, lineText);
    const seen = new Set<string>();
    for (const line of list) {
      const value = lineOptionValue(line);
      if (!value || seen.has(value)) continue;
      seen.add(value);
      opts.push({
        value,
        label: labels.get(value) ?? translate("monitor.lineNameUnavailable"),
        hint: lineEstimateHint(line),
      });
    }
    const savedRaw = savedLine?.trim() ?? "";
    const resolvedSaved = resolveLineValue(savedRaw, list);
    if (savedRaw && !opts.some((option) => option.value === resolvedSaved)) {
      // 不直接把内部线路 ID 当文案展示；不再用 monitor.lineUnavailable 概括临时状态，
      // 而是区分未加载/加载中/请求失败/未确认，用户可改回自动。
      const state = resolveLineState({ savedLine: savedRaw, loadState, lines: items });
      opts.push({
        value: savedRaw,
        label: t("monitor.lineSavedState", { state: t(lineStateKey(state.selection)) }),
      });
    }
    return opts;
  };

  const platformOptions = PLATFORMS.map((key) => ({
    key,
    label: t("platformName." + key),
    count: counts[key] ?? 0,
  })).filter((item) => item.count > 0);

  // 删除房间或清空标签后若当前筛选维度已无房间，自动回退「全部」，避免列表卡在空白筛选态。
  useEffect(() => {
    if (platform !== "all" && (counts[platform] ?? 0) === 0) {
      setPlatform("all");
    }
  }, [platform, counts]);

  useEffect(() => {
    if (tag !== "all" && !tagOptions.some((item) => item.value === tag)) {
      setTag("all");
    }
  }, [tag, tagOptions]);

  const platformLabel = platform === "all" ? t("monitor.filterPlatform") : t("platformName." + platform);
  const tagLabel = tag === "all" ? t("monitor.filterTag") : tag;

  const titleStateText = (value: string | null | undefined) => {
    const info = parseRoomTitleState(value);
    if (!info) return null;
    return {
      ...info,
      short: info.checked == null ? t(info.shortKey) : t(info.shortKey, { checked: info.checked }),
      detail: info.checked == null ? t(info.detailKey) : t(info.detailKey, { checked: info.checked }),
    };
  };

  const toggleRecording = (view: RoomView) => {
    if (!view.recording && view.recordingTransition === "starting") return;
    const isRecording = Boolean(view.recording);
    void run(
      view.room.id,
      async () => {
        if (isRecording) return recordStop(view.room.id);
        try {
          return await recordStart(view.room.id);
        } catch (error) {
          if (view.room.platform !== "soop") throw error;
          const code = (error as {code?: string})?.code;
          if (code === "soop_login") {
            setLoginRoom(view.room);
            return;
          }
          if (!isSoopRoomPasswordErrorCode(code)) throw error;
          retryRecording.current = view.room.id;
          setPasswordRoom(view.room);
        }
      },
      "record",
    );
  };

  const toggleMonitor = (view: RoomView, paused: boolean) => {
    const wasRecording = Boolean(view.recording);
    void run(view.room.id, async () => {
      await roomSetMonitor(view.room.id, paused);
      if (paused && wasRecording) notify.info(t("monitor.monitorPausedRecording"));
    });
  };

  // 抽屉打开时的快捷键：W 观看、R 开录/停录、F 刷新；输入框里不抢键。
  useEffect(() => {
    if (!selectedId || !hasSelectedRoom) return;
    const onKey = (event: KeyboardEvent) => {
      if (layerHandlesKey(event, drawerRef.current)) return;
      if (busyRef.current[selectedId] || event.metaKey || event.ctrlKey || event.altKey) return;
      const target = event.target as HTMLElement | null;
      if (target?.closest("input, textarea, select, [contenteditable='true']")) return;
      const view = views.find((item) => item.room.id === selectedId);
      if (!view) return;
      if (event.key === "w" || event.key === "W") {
        event.preventDefault();
        if (view.room.isLive) void openWatch(view.room.id);
      } else if (event.key === "r" || event.key === "R") {
        event.preventDefault();
        if (view.room.isLive || view.recording) toggleRecording(view);
      } else if (event.key === "f" || event.key === "F") {
        event.preventDefault();
        refreshRoom(view.room.id);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [selectedId, hasSelectedRoom, views, openWatch, refreshRoom]);

  const togglePick = (view: RoomView) => {
    const room = view.room;
    if (!room.isLive) return;
    // 行元素可能来自缓存，闭包里的 picked 会过期，统一读 ref 再写回。
    const current = pickedRef.current;
    if (current.has(room.id)) {
      const next = new Set(current);
      next.delete(room.id);
      pickedRef.current = next;
      setPicked(next);
      return;
    }
    if (current.size >= 4) {
      notify.warning(t("monitor.maxSelection"));
      return;
    }
    const next = new Set(current).add(room.id);
    pickedRef.current = next;
    setPicked(next);
  };

  // 行内容只依赖房间数据与几个行级状态：签名不变时复用 React 元素，
  // 在线人数刷新/别的行开录都不会让整张表重建 DOM。
  const renderRowCached = (view: RoomView) => {
    const room = view.room;
    const roomBusy = busyMap[room.id] ?? null;
    const busy = roomBusy !== null;
    const rowReportId = monitorReportIdForView(view);
    const gap = rowReportId ? recordingGapStatus(t, reportsById[rowReportId]) : null;
    const sig = JSON.stringify({
      view,
      gap,
      selected: selectedId === room.id,
      picked: picked.has(room.id),
      busy,
      action: roomBusy === "watch" || roomBusy === "record" ? roomBusy : null,
      removeDone,
      locale,
      files: Boolean(onOpenRoomFiles),
      tasks: Boolean(onOpenTasks),
    });
    const hit = rowCache.current.get(room.id);
    if (hit?.sig === sig) return hit.node;
    const node = renderRow(view, gap);
    rowCache.current.set(room.id, { sig, node });
    return node;
  };

  const renderRow = (view: RoomView, gap: ReturnType<typeof recordingGapStatus>) => {
    const room = view.room;
    const titleMissing = isLiveTitleMissing(view);
    const pageTitle = displayRoomTitle(view, t("monitor.titleMissing"), room.roomKey);
    const isRecording = Boolean(view.recording);
    const titleState = titleStateText(view.titleState);
    const recordStatus = recordingStatus(t, view);
    const isSelected = selectedId === room.id;
    const isPicked = picked.has(room.id);
    const roomBusy = busyMap[room.id] ?? null;
    const busy = roomBusy !== null;
    const watchBusy = roomBusy === "watch";
    const starting = !isRecording && view.recordingTransition === "starting";
    const recordBusy = roomBusy === "record" || starting;
    const last = starting ? undefined : lastByRoom.get(room.id);
    const rowTime = roomTimeLabel(room, view.recording, last);
    const start = dateTimeParts(rowTime?.seconds);
    // 录制中只看当前正式录制快照，绝不回退或混合 room.lastSession*；
    // 停录后使用最近一场汇总（含 lastSessionSpecsMixed）；从未录制时仅展示目标画质。
    const resolvedSpec = resolveRoomMediaSpec(view);
    const rawRowTarget = view.recording
      ? usableQualityName(view.recording.targetQuality)
        ? qualityText(view.recording.targetQuality)
        : qualityLabelForQn(room.platform, room.id, view.recording.targetQn, "record")
      : qualityLabelForQn(room.platform, room.id, room.recordQn, "record");
    const rowTargetQuality = stripQualityMediaSuffix(rawRowTarget) ?? rawRowTarget;
    const rowSpec = resolvedSpec.spec && !resolvedSpec.spec.specsMixed
      ? recordingSpecLines(resolvedSpec.spec, key => t(key), { localizeQuality: qualityText })
      : null;
    const rowSpecLabel = rowSpec
      ? t("mediaSpec.pair", rowSpec)
      : resolvedSpec.spec ? mediaSpecLabel(resolvedSpec.spec) : null;
    const rowQuality = rowSpec?.quality ?? rowSpecLabel ?? rowTargetQuality;
    const rowSpecTooltipLabel =
      resolvedSpec.source === "recording" ? t("monitor.actualSpec") : t("monitor.lastSessionSpec");
    const rowSpecTooltipValue = rowSpecLabel ?? t("monitor.notRecordedYet");
    const rowRestore = formatRestore(
      parseRestoreInfo(view.recording),
      {
        target: rowTargetQuality,
        actual: rowSpec?.quality ?? rowTargetQuality,
        line: formatActualLineLabel(view.recording?.line, t, lineText),
      },
      (key, params) => (params ? t(key, params) : t(key)),
    );
    const rowRestoreTitle = rowRestore
      ? [rowRestore.detail, ...rowRestore.meta].join(" ")
      : null;
    const durationMs = last?.durationMs ?? 0;
    return (
      <div
        key={room.id}
        style={{ ...gridStyle, minHeight: ROW_H }}
        className={cx(
          "monitor-row grid cursor-default items-center border-b border-line px-5 py-0.5 text-left transition-colors",
          isPicked ? "bg-accent-soft" : isSelected ? "bg-raised/60" : "hover:bg-raised/70",
        )}
      >
        <div className="relative aspect-video w-[120px]">
          <Thumb
            room={room}
            recording={isRecording}
            lastAt={last ? last.startedAt : null}
            locale={locale}
          />
          {room.isLive ? (
            <div className="absolute right-0 top-0">
              <Checkbox
                checked={isPicked}
                onCheckedChange={() => togglePick(view)}
                aria-label={t("monitor.selectHint")}
                tone="overlay"
              />
            </div>
          ) : null}
        </div>
        <div className="col-span-2 grid items-center" style={{ gridTemplateColumns: STATUS_COLUMNS[locale], columnGap: COLUMN_GAP }}>
          <StatusLabel status={liveStatus(t, view)} />
          <div className="flex min-w-0 flex-col gap-0.5">
            <StatusLabel status={recordStatus} />
            {recordStatus.previous ? (
              <span className="wrap-anywhere text-caption leading-4 text-muted" title={recordStatus.detail}>
                {recordStatus.previous}
              </span>
            ) : null}
            {gap ? (
              <span className="wrap-anywhere text-caption leading-4 text-warn" title={gap.detail}>
                {isRecording || recordStatus.previous ? gap.label : t("monitor.previousStatus", { status: gap.label })}
              </span>
            ) : null}
            {titleState ? (
              <span
                className={cx(
                  "wrap-anywhere text-caption leading-4",
                  titleState.tone === "warn" ? "text-warn" : "text-muted",
                )}
                title={titleState.detail}
              >
                {titleState.short}
              </span>
            ) : null}
          </div>
        </div>
        <span className="truncate text-body text-ink-soft">{t("platformName." + room.platform)}</span>
        <span className="flex min-w-0 items-center gap-2">
          <Avatar room={room} size={26} />
          <span className="min-w-0 flex-1">
            <span
              className="line-clamp-2 text-balance wrap-anywhere text-strong font-medium leading-5 text-ink"
              title={room.hostName || pageTitle}
            >
              {room.hostName || pageTitle}
            </span>
            <span
              className="mt-0.5 line-clamp-3 text-balance wrap-anywhere text-caption leading-4 text-muted"
              title={pageTitle}
            >
              {titleMissing ? <span className="text-faint">{pageTitle}</span> : pageTitle}
            </span>
            <SoopAccess access={view.soopAccess} />
          </span>
        </span>
        <span className="min-w-0">
          <InlineNote room={room} />
        </span>
        <span className="min-w-0">
          <InlineTags room={room} />
        </span>
        <span className="flex min-w-0 flex-col justify-center">
          <button
            type="button"
            onClick={() => {
              pendingSettingsScroll.current = room.id;
              setSelectedId(room.id);
            }}
            title={`${rowSpecTooltipLabel}: ${rowSpecTooltipValue}\n${t("monitor.targetQuality")}: ${rowTargetQuality}${rowRestoreTitle ? `\n${rowRestoreTitle}` : ""}`}
            className="focus-ring flex min-w-0 flex-col items-start gap-0.5 rounded-ctl text-left leading-4 text-ink-soft transition-colors hover:text-ink"
          >
            <span className={cx("max-w-full line-clamp-2 text-balance wrap-anywhere", locale === "en-US" ? "text-caption" : "text-body")}>
              {locale === "en-US" ? rowQuality.replace(t("watch.qualityText.highFrameRate"), "HFR") : rowQuality}
            </span>
            {rowSpec ? (
              <span className="tnum whitespace-nowrap text-caption text-muted">{rowSpec.resolution}</span>
            ) : null}
          </button>
          {rowRestore ? (
            <span
              className={cx(
                "wrap-anywhere text-meta leading-4",
                rowRestore.tone === "warn"
                  ? "text-warn"
                  : rowRestore.tone === "success"
                    ? "text-live"
                    : "text-muted",
              )}
              title={rowRestoreTitle ?? undefined}
            >
              {rowRestore.short}
            </span>
          ) : null}
        </span>
        <div className="tnum flex min-w-0 flex-col gap-0.5 pr-2 text-caption leading-4 text-muted">
          {start ? <span>{start.date}</span> : null}
          {rowTime ? (
            <div
              className="flex items-baseline justify-between gap-1"
              title={
                view.recording?.startedAt && rowTime.key === "monitor.timeLiveStart"
                  ? t("monitor.timeRecordingStart") + " " + datetime(view.recording.startedAt)
                  : undefined
              }
            >
              <span>{t(rowTime.key)}</span>
              <span className="text-ink-soft">{start?.time ?? "—"}</span>
            </div>
          ) : null}
          {view.recording || last ? (
            <div className="flex flex-wrap items-baseline justify-between gap-x-1">
              <span>{t(view.recording ? "monitor.timeRecorded" : "monitor.timeLastDuration")}</span>
              <span className={cx("text-body", isRecording ? STATUS_TEXT[recordStatus.tone] : "text-ink-soft")}>
                {view.recording ? (
                  <LiveDuration key={view.recording.taskId ?? view.recording.sessionId} roomId={room.id} sessionId={view.recording.sessionId} mediaDurationMs={view.recording.mediaDurationMs} taskElapsedBaseMs={view.recording.taskElapsedBaseMs} />
                ) : (
                  recordedClock(durationMs)
                )}
              </span>
            </div>
          ) : null}
          {view.recording?.deadlineMs != null ? (
            <WaitingRemaining deadlineMs={view.recording.deadlineMs} layout="row" />
          ) : null}
          {!rowTime && !view.recording && !last ? <span className="text-faint">—</span> : null}
        </div>
        <span className="relative flex items-center justify-end gap-1.5">
          <FloatingButtonGroup
            label={t("monitor.rowActions")}
            variant="muted"
            size="sm"
            style={ROW_ACTION_GROUP_STYLE}
            items={[
              {
                id: "watch",
                label: room.isLive ? t("monitor.watch") : t("monitor.watchOfflineShort"),
                reserveLabels: [t("monitor.watch"), t("monitor.watchOfflineShort")],
                tone: "accent",
                disabled: !room.isLive,
                loading: watchBusy,
                onSelect: () => {
                  if (busy) return;
                  void openWatch(room.id);
                },
              },
              {
                id: "record",
                label: isRecording ? t("monitor.stop") : t("monitor.rec"),
                reserveLabels: [t("monitor.rec"), t("monitor.stop")],
                tone: isRecording ? "danger" : "default",
                disabled: starting || (!room.isLive && !isRecording),
                loading: recordBusy,
                onSelect: () => {
                  if (busy) return;
                  toggleRecording(view);
                },
              },
              { type: "separator" },
              {
                id: "files",
                label: t("monitor.openMedia"),
                icon: <FilePlay />,
                iconOnly: true,
                disabled: !onOpenRoomFiles,
                onSelect: () => onOpenRoomFiles?.(room),
              },
            ]}
          />
          <DropdownMenu
            label={t("monitor.more")}
            ariaLabel={t("monitor.more")}
            icon={
              <svg width="15" height="15" viewBox="0 0 16 16" fill="currentColor" aria-hidden>
                <circle cx="3" cy="8" r="1.3" />
                <circle cx="8" cy="8" r="1.3" />
                <circle cx="13" cy="8" r="1.3" />
              </svg>
            }
            iconOnly
            variant="bare"
            size="sm"
            align="end"
            onOpenChange={(open) => {
              if (open) setRemoveDone(false);
            }}
            footer={
              <HoldToConfirm
                label={t("monitor.holdRemove")}
                confirmedLabel={t("monitor.removeDone")}
                holdHint={t("monitor.holdRemoveHint", { seconds: (1.4).toLocaleString(i18n.language, { maximumFractionDigits: 1 }) })}
                locale={i18n.language}
                duration={1400}
                tone="danger"
                confirmed={removeDone}
                disabled={busy}
                className="w-full"
                onConfirm={() => {
                  setRemoveDone(true);
                  void removeRoom(room).then((ok) => {
                    if (!ok) setRemoveDone(false);
                  });
                }}
              />
            }
            items={[
              ...(room.platform === "soop" ? [{ key: "room-password", label: t("soop.room"), onSelect: () => setPasswordRoom(room) }] : []),
              {
                key: "detail",
                label: t("monitor.detailSettings"),
                onSelect: () => {
                  pendingSettingsScroll.current = null;
                  setSelectedId(room.id);
                },
              },
              {
                key: "refresh",
                label: t("monitor.refreshInfo"),
                onSelect: () => refreshRoom(room.id),
              },
              {
                key: "pause",
                label: room.monitorPaused ? t("monitor.resumeMonitor") : t("monitor.pauseMonitor"),
                separatorBefore: true,
                onSelect: () => toggleMonitor(view, !room.monitorPaused),
              },
              {
                key: "auto-record",
                label: room.autoRecord ? t("monitor.autoRecordOff") : t("monitor.autoRecordOn"),
                disabled: room.monitorPaused,
                onSelect: () =>
                  void run(room.id, async () => {
                    await roomSetAutoRecord(room.id, !room.autoRecord);
                    notify.success(
                      room.autoRecord
                        ? t(isRecording ? "monitor.autoRecordDisabledRecording" : "monitor.autoRecordDisabled")
                        : t("monitor.autoRecordEnabled"),
                    );
                  }),
              },
              {
                key: "reveal",
                label: t("monitor.reveal"),
                disabled: !last,
                onSelect: () => void reveal(room.id),
              },
            ]}
          />
        </span>
      </div>
    );
  };
  const renderPanel = (view: RoomView) => {
    const room = view.room;
    const titleMissing = isLiveTitleMissing(view);
    const roomBusy = busyMap[room.id] ?? null;
    const busy = roomBusy !== null;
    const last = lastByRoom.get(room.id);
    const recording = view.recording;
    const isRecording = Boolean(recording);
    const starting = !isRecording && view.recordingTransition === "starting";
    const reportId = monitorReportIdForView(view);
    const panelReport = reportId ? reportsById[reportId] : undefined;
    const resolvedSpec = resolveRoomMediaSpec(view);
    const panelSpecLabel = resolvedSpec.spec ? mediaSpecLabel(resolvedSpec.spec) : null;
    const panelSpecEntry = {
      label:
        resolvedSpec.source === "recording" ? t("monitor.actualSpec") : t("monitor.lastSessionSpec"),
      value: panelSpecLabel ?? t("monitor.notRecordedYet"),
    };
    const panelReportLines = formatRecordingReport(
      panelReport,
      (key, params) => (params ? t(key, params) : t(key)),
      {
        detail: true,
        localizeQuality: (value) => qualityText(value),
        localizeLine: (value) => lineText(value),
      },
    ).map((line) => line.text);
    const panelStatus = recording || view.recordingTransition ? recordingStatus(t, view) : liveStatus(t, view);
    const titleState = titleStateText(view.titleState);
    const recordingFile = recording?.filePath.split(/[\\/]/).pop() ?? "";
    const lastLabel = last
      ? `${datetime(last.startedAt)} · ${last.durationMs ? recordedClock(last.durationMs) : "—"}`
      : "—";
    const lastResultLabel = room.lastSessionStatus
      ? [
          t("monitor.status." + room.lastSessionStatus, { defaultValue: room.lastSessionStatus }),
          room.lastSessionReason
            ? t("monitor.reason." + room.lastSessionReason, { defaultValue: room.lastSessionReason })
            : null,
          room.lastSessionFileSize > 0 ? size(room.lastSessionFileSize) : null,
        ]
          .filter(Boolean)
          .join(" · ")
      : "—";
    const activeRecording = recording as ActiveRecording | null;
    const recordControlsKey = streamOptionKey(room.id, room.recordQn, true, recordSettings);
    const matchedRecordControls =
      recordOptions &&
      recordOptions.recording &&
      recordOptions.roomId === room.id &&
      recordOptions.qn === room.recordQn &&
      recordOptions.effectiveQn === recordControlsKey.effectiveQn &&
      recordOptions.sceneKey === recordControlsKey.sceneKey &&
      recordOptions.codec === recordControlsKey.codec &&
      recordOptions.sourceFormat === recordControlsKey.sourceFormat
        ? recordOptions
        : null;
    const recordControls =
      recordOptionsLoad === "error" || recordOptionsLoad === "not-live"
        ? null
        : matchedRecordControls;
    const recordLinesLoadState: LineLoadState =
      recordOptionsLoad === "success" && !matchedRecordControls ? "idle" : recordOptionsLoad;
    const availableLines = recordControls?.lines ?? null;
    const linePolicy = soopSourceHint(room.platform, recordLinesLoadState === "success" ? availableLines : null)
      ?? (room.platform === "soop" ? "soop.sourcePolicy" : "monitor.linePolicy");
    const cleanedActualQuality = stripQualityMediaSuffix(recording?.quality);
    const actualQuality = cleanedActualQuality
      ? (qualityText(cleanedActualQuality) || cleanedActualQuality)
      : "";
    const rawActiveTargetQuality = recording
      ? qualityLabelForQn(room.platform, room.id, recording.targetQn, "record", {
          loaded: recordControls?.qualities.find((quality) => quality.qn === recording.targetQn),
          target: { qn: recording.targetQn, label: recording.targetQuality },
        })
      : "";
    const activeTargetQuality =
      stripQualityMediaSuffix(rawActiveTargetQuality) ?? rawActiveTargetQuality;
    const actualQualityLabel = actualQuality || "—";
    const qualityState = activeRecording?.qualityState ?? null;
    const actualLineBase = formatActualLineLabel(recording?.line, t, lineText);
    const actualLineLabel =
      recording && qualityState === "alternate"
        ? t("monitor.lineAlternateActual", { line: actualLineBase })
        : actualLineBase;
    const actualCodecLabel = recording
      ? recordingCodecLabel(recording.codec) || t("monitor.pendingValue")
      : "—";
    const actualFormatLabel = recording
      ? sourceFormatLabel(recording.sourceFormat) || t("monitor.pendingValue")
      : "—";
    const savedCodecLabel = recordSettings
      ? preferenceCodecLabel(recordSettings.recordCodec, t("settings.codecAuto"))
      : "";
    const savedFormatLabel = recordSettings
      ? preferenceFormatLabel(recordSettings.recordSourceFormat, t("settings.formatAuto"))
      : "";
    const savedPreferenceLabel =
      savedCodecLabel && savedFormatLabel
        ? [savedCodecLabel, savedFormatLabel].join(" · ")
        : "—";
    const activeLineResolved = resolveLineValue(activeRecording?.savedLine, availableLines);
    const activePreferredLine = activeRecording?.savedLine
      ? lineLabelForSelection(activeRecording.savedLine, availableLines, recordLinesLoadState)
      : t("monitor.lineAuto");
    const restoreNotice = formatRestore(
      parseRestoreInfo(recording),
      {
        target: activeTargetQuality || actualQualityLabel || "—",
        actual: actualQualityLabel || activeTargetQuality || "—",
        line: actualLineBase,
      },
      (key, params) => (params ? t(key, params) : t(key)),
    );
    let qualityStateNotice = "";
    if (recording) {
      if (qualityState === "lower") {
        qualityStateNotice = t("monitor.qualityState.lower", {
          target: activeTargetQuality || "—",
          actual: actualQualityLabel,
        });
      } else if (qualityState === "higher") {
        qualityStateNotice = t("monitor.qualityState.higher", {
          target: activeTargetQuality || "—",
          actual: actualQualityLabel,
        });
      } else if (qualityState === "deferred") {
        qualityStateNotice = t("monitor.qualityState.deferred", {
          target: activeTargetQuality || "—",
          actual: actualQualityLabel,
        });
      } else if (qualityState === "alternate") {
        qualityStateNotice = t("monitor.qualityState.alternate", {
          quality: actualQualityLabel,
          line: actualLineBase,
          preferred: activePreferredLine,
        });
      }
      // 不再按展示名差异推断目标/实际变化：同档更名、标签更新或本地化差异不算降档/差异告警，
      // 只有后端确认的 qualityState 才显示档位状态。
    }
    const effectiveRoomTargetQn = effectiveRecordQn(room, recordSettings);
    const targetPending = Boolean(
      recording && effectiveRoomTargetQn !== recording.targetQn,
    );
    const pendingLineState = resolveLineState({
      savedLine: room.recordLine,
      loadState: recordLinesLoadState,
      lines: availableLines,
    });
    const roomLineResolved = resolveLineValue(room.recordLine, availableLines);
    const hasSavedLineInfo = activeRecording?.savedLine !== undefined;
    const linePending = Boolean(
      recording && hasSavedLineInfo && roomLineResolved !== activeLineResolved,
    );
    const codecPending = Boolean(
      recording &&
        recordSettings &&
        ((recording.savedCodec != null && recordSettings.recordCodec !== recording.savedCodec) ||
          (recording.savedSourceFormat != null &&
            recordSettings.recordSourceFormat !== recording.savedSourceFormat)),
    );
    const pending = targetPending || linePending || codecPending;
    const pendingTargetQn = room.recordQn === 0 ? effectiveRoomTargetQn : room.recordQn;
    const pendingTargetLabel =
      room.recordQn === 0 && effectiveRoomTargetQn === RECORD_FOLLOW_GLOBAL_QN
        ? t("monitor.followGlobalHighest")
        : qualityLabelForQn(room.platform, room.id, pendingTargetQn, "record", {
            loaded: recordControls?.qualities.find((quality) => quality.qn === pendingTargetQn),
            target:
              recording && recording.targetQn === pendingTargetQn
                ? { qn: recording.targetQn, label: recording.targetQuality }
                : null,
          });
    const pendingLineLabel = lineLabelForSelection(
      room.recordLine,
      availableLines,
      recordLinesLoadState,
    );
    const pendingPreferenceLabel =
      savedCodecLabel && savedFormatLabel
        ? t("monitor.pendingCodecFormat", {
            codec: savedCodecLabel,
            format: savedFormatLabel,
          })
        : null;
    const pendingSummary = [
      targetPending ? pendingTargetLabel : null,
      linePending ? pendingLineLabel : null,
      codecPending ? pendingPreferenceLabel : null,
    ]
      .filter(Boolean)
      .join(" · ");
    const previewLine =
      recordControls && room.recordLine
        ? (availableLines?.find((line) => lineOptionValue(line) === roomLineResolved) ?? null)
        : null;
    const autoLineLoadKind =
      recordLinesLoadState === "loading"
        ? "loading"
        : recordLinesLoadState === "not-live"
          ? "not-live"
          : recordLinesLoadState === "error"
            ? "load-failed"
            : recordLinesLoadState === "success"
              ? "auto"
              : "not-loaded";
    // 当前正在使用的替代线路和下次生效的设置分别展示，互不覆盖。
    const displayLineState =
      pendingLineState.selection === "auto" ? autoLineLoadKind : pendingLineState.selection;
    const loadHint = {
      "not-loaded": t("monitor.lineStatusNotLoaded"),
      loading: t("monitor.lineStatusLoading"),
      "load-failed": t("monitor.lineStatusLoadFailed"),
      "not-live": t("monitor.lineStatusNotLive"),
      unconfirmed: t("monitor.lineStatusUnconfirmed"),
      confirmed: "",
      auto: "",
    }[displayLineState];
    const lineStatusText = loadHint || (qualityState === "alternate"
      ? t("monitor.lineStatusAlternate", { line: actualLineBase })
      : "");
    const singleCandidate = linePolicy === "soop.singleHls"
      ? availableLines?.find(line => !line.unavailableReason && line.candidates === 1)
      : null;
    const autoHint = room.platform === "soop"
      ? singleCandidate ? lineEstimateHint(singleCandidate) : t(linePolicy)
      : undefined;
    const previewLineLabel = loadHint || (previewLine
      ? lineEstimateHint(previewLine)
      : autoHint ?? (!room.recordLine && savedCodecLabel && savedFormatLabel
        ? t("monitor.lineAutoHint", { codec: savedCodecLabel, format: savedFormatLabel })
        : t("monitor.lineQualityPending")));
    const panelTargetQuality = qualityLabelForQn(room.platform, room.id, room.recordQn, "record", {
      loaded: recordControls?.qualities.find((quality) => quality.qn === room.recordQn),
      target: recording ? { qn: recording.targetQn, label: recording.targetQuality } : null,
    });
    const roomTags = parseTags(room.tags);
    return createPortal(
      <div className="fixed inset-0 z-50 flex justify-end">
        <button
          type="button"
          aria-label={t("monitor.closeDetail")}
          onClick={() => {
            pendingSettingsScroll.current = null;
            setSelectedId(null);
          }}
          className="absolute inset-0 animate-fade-in bg-black/35 backdrop-blur-[2px]"
        />
        <aside
          ref={drawerRef}
          role="dialog"
          aria-modal="true"
          aria-label={t("monitor.detailSettings")}
          tabIndex={-1}
          className="relative flex h-full w-[min(440px,94vw)] animate-sheet flex-col border-l border-line bg-surface shadow-pop outline-none"
        >
          <div className="flex items-start justify-between gap-3 border-b border-line px-5 py-4">
            <div className="min-w-0">
              <h2 className="text-strong font-semibold text-ink">{t("monitor.detailSettings")}</h2>
              <p className="mt-0.5 truncate text-caption leading-4 text-muted">
                {t("platformName." + room.platform)} · {room.roomKey}
              </p>
            </div>
            <div className="flex shrink-0 items-center gap-1">
              <button
                type="button"
                onClick={() => {
                  pendingSettingsScroll.current = null;
                  setSelectedId(null);
                }}
                aria-label={t("monitor.closeDetail")}
                className="focus-ring -mr-1 flex h-7 w-7 shrink-0 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink"
              >
                <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden>
                  <path d="M2.5 2.5 9.5 9.5M9.5 2.5 2.5 9.5" strokeLinecap="round" />
                </svg>
              </button>
            </div>
          </div>
          <div className="min-h-0 flex-1 overflow-auto px-5 py-4">
            <button
              type="button"
              onClick={() => void openWatch(room.id)}
              disabled={busy || !room.isLive}
              aria-label={room.isLive ? t("monitor.watch") : t("monitor.watchOffline")}
              title={room.isLive ? t("monitor.watch") : t("monitor.watchOffline")}
              className={cx(
                "focus-ring group relative block w-full cursor-pointer overflow-hidden rounded-card p-0 text-left disabled:cursor-not-allowed disabled:opacity-60",
                room.isLive &&
                  "[&_img]:transition-transform [&_img]:duration-300 [&_img]:ease-out group-hover:[&_img]:scale-[1.02]",
              )}
            >
              <div className="aspect-video w-full">
                <Thumb
                  room={room}
                  recording={isRecording}
                  lastAt={last ? last.startedAt : null}
                  locale={locale}
                />
              </div>
              {room.isLive ? (
                <span className="pointer-events-none absolute inset-0 flex items-center justify-center bg-black/0 opacity-0 transition-opacity duration-150 group-hover:bg-black/25 group-hover:opacity-100 group-focus-visible:bg-black/25 group-focus-visible:opacity-100">
                  <span className="flex h-11 w-11 items-center justify-center rounded-full bg-black/55 text-white shadow-pop ring-1 ring-white/25 backdrop-blur-sm">
                    <svg width="16" height="16" viewBox="0 0 16 16" fill="currentColor" aria-hidden>
                      <path d="M5.6 3.7a.75.75 0 0 1 1.14-.64l5.9 4.3a.75.75 0 0 1 0 1.28l-5.9 4.3a.75.75 0 0 1-1.14-.64V3.7Z" />
                    </svg>
                  </span>
                </span>
              ) : null}
            </button>

            <div className="mt-3 flex items-center gap-2 text-body">
              <StatusLabel status={panelStatus} />
              {room.isLive && room.startedAt ? (
                <span className="tnum text-muted">{t("monitor.detailStarted")} {hhmm(room.startedAt, room.platform === "soop" && room.soopStartSource?.endsWith("_second"))}
                  {room.platform === "soop" && room.soopStartSource && <>
                    {" · "}{t(room.soopStartSource.startsWith("favorite_") ? "soop.favoriteStart" : "soop.stationStart")}
                    {" · "}{t(room.soopStartSource.endsWith("_minute") ? "soop.minutePrecision" : "soop.secondPrecision")}
                  </>}
                </span>
              ) : null}
            </div>
            <h3 className="mt-1.5 text-heading font-semibold leading-[22px] text-ink">
              {titleMissing ? (
                <span className="text-faint">{t("monitor.titleMissing")}</span>
              ) : (
                room.title || room.roomKey
              )}
            </h3>
            {titleState ? (
              <div
                role="note"
                className={cx(
                  "mt-1.5 break-words rounded-ctl border px-2.5 py-2 text-caption leading-4",
                  titleState.tone === "warn"
                    ? "border-warn/30 bg-warn/10 text-warn"
                    : "border-line bg-raised/50 text-ink-soft",
                )}
              >
                {titleState.detail}
              </div>
            ) : null}
            <div className="mt-2 flex items-center gap-2">
              <Avatar room={room} size={20} />
              <span className="min-w-0 flex-1 truncate text-body text-muted">{room.hostName || "—"}</span>
            </div>
            <div className="mt-1.5 flex items-center gap-2">
              <p className="min-w-0 flex-1 truncate text-caption text-faint" title={room.canonicalUrl}>
                {room.canonicalUrl}
              </p>
              <button
                type="button"
                onClick={() => void copyText(room.canonicalUrl)}
                aria-label={t("common.copy")}
                title={t("common.copy")}
                className="focus-ring flex h-6 w-6 shrink-0 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink"
              >
                <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
                  <rect x="5.2" y="5.2" width="8.3" height="8.3" rx="1.4" />
                  <path d="M10.8 5.2V3.8a1.4 1.4 0 0 0-1.4-1.4H3.8a1.4 1.4 0 0 0-1.4 1.4v5.6a1.4 1.4 0 0 0 1.4 1.4h1.4" />
                </svg>
              </button>
            </div>
            {roomTags.length > 0 ? (
              <div className="mt-2 flex flex-wrap gap-1.5">
                {roomTags.map((tag) => (
                  <TagBadge key={tag} tag={tag} className="text-meta leading-4" />
                ))}
              </div>
            ) : null}
            {room.note ? (
              <p className="mt-2 whitespace-pre-wrap rounded-ctl bg-raised/60 px-2 py-1.5 text-caption leading-4 text-muted">
                {room.note}
              </p>
            ) : null}

            <div className="mt-3 grid grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto_auto] gap-2">
              <Button
                size="md"
                variant="primary"
                className="w-full"
                disabled={busy || !room.isLive}
                title={room.isLive ? t("monitor.watch") : t("monitor.watchOffline")}
                loading={roomBusy === "watch"}
                onClick={() => void openWatch(room.id)}
              >
                {room.isLive ? t("monitor.watch") : t("monitor.watchOfflineShort")}
              </Button>
              <Button
                size="md"
                variant={isRecording ? "recording" : "secondary"}
                className="w-full"
                disabled={busy || starting || (!room.isLive && !isRecording)}
                loading={roomBusy === "record" || starting}
                onClick={() => toggleRecording(view)}
              >
                {isRecording ? t("monitor.stopRecord") : t("monitor.startRecord")}
              </Button>
              <Button
                size="md"
                variant="secondary"
                disabled={busy}
                onClick={() => refreshRoom(room.id)}
              >
                {t("common.refresh")}
              </Button>
              <DropdownMenu
                label={t("monitor.more")}
                ariaLabel={t("monitor.more")}
                icon={
                  <svg width="15" height="15" viewBox="0 0 16 16" fill="currentColor" aria-hidden>
                    <circle cx="3" cy="8" r="1.3" />
                    <circle cx="8" cy="8" r="1.3" />
                    <circle cx="13" cy="8" r="1.3" />
                  </svg>
                }
                iconOnly
                variant="bare"
                size="sm"
                align="end"
                items={[
                  ...(room.platform === "soop" ? [{ key: "room-password", label: t("soop.room"), onSelect: () => setPasswordRoom(room) }] : []),
                  {
                    key: "browser",
                    label: t("monitor.openBrowser"),
                    onSelect: () => void openRoomUrl(room.canonicalUrl),
                  },
                  {
                    key: "media",
                    label: t("monitor.openMedia"),
                    disabled: !onOpenRoomFiles,
                    separatorBefore: true,
                    onSelect: () => onOpenRoomFiles?.(room),
                  },
                  {
                    key: "tasks",
                    label: t("monitor.openTasks"),
                    disabled: !onOpenTasks,
                    onSelect: () => onOpenTasks?.(room.id),
                  },
                ]}
              />
            </div>

            {recording ? (
              <>
                <h3 className="mt-5 flex items-center gap-1 text-caption font-medium text-muted">
                  {t("monitor.currentRecording")}
                  <InfoTip content={t("monitor.tip.currentRecording")} />
                </h3>
                <div className="mt-2 animate-fade-rise overflow-hidden rounded-card border border-line bg-surface">
                  <div className="flex items-start gap-3 px-3 py-2.5">
                    <div className="min-w-0 flex-1">
                      <div className="flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-1 text-caption text-muted">
                        <span>{t("monitor.timeRecorded")}</span>
                        <span className={cx("tnum text-body", STATUS_TEXT[panelStatus.tone])}>
                          <LiveDuration key={recording.taskId ?? recording.sessionId} roomId={room.id} sessionId={recording.sessionId} mediaDurationMs={recording.mediaDurationMs} taskElapsedBaseMs={recording.taskElapsedBaseMs} />
                        </span>
                        {recording.deadlineMs != null ? (
                          <WaitingRemaining deadlineMs={recording.deadlineMs} layout="inline" />
                        ) : null}
                      </div>
                      {panelStatus.detail ? (
                        <div className="mt-0.5 text-caption leading-4 text-warn">
                          {panelStatus.detail}
                        </div>
                      ) : null}
                      <div className="mt-0.5 break-words text-caption text-faint">
                        {panelSpecLabel ?? actualQualityLabel} · {actualLineLabel} · {actualCodecLabel} · {actualFormatLabel}
                      </div>
                      {qualityStateNotice ? (
                        <div
                          className={cx(
                            "mt-0.5 text-caption leading-4",
                            qualityState === "higher" || qualityState === "deferred"
                              ? "text-warn"
                              : "text-ink-soft",
                          )}
                        >
                          {qualityStateNotice}
                        </div>
                      ) : null}
                      {restoreNotice ? (
                        <div
                          role="status"
                          className={cx(
                            "mt-1.5 rounded-ctl border px-2 py-1.5 text-caption leading-4",
                            restoreNotice.tone === "success"
                              ? "border-live/25 bg-live/10 text-live"
                              : restoreNotice.tone === "warn"
                                ? "border-warn/30 bg-warn/10 text-warn"
                                : "border-line bg-raised/50 text-ink-soft",
                          )}
                        >
                          <div className="break-words">{restoreNotice.detail}</div>
                          {restoreNotice.meta.length > 0 ? (
                            <div className="mt-0.5 text-meta text-muted">
                              {restoreNotice.meta.join(" · ")}
                            </div>
                          ) : null}
                        </div>
                      ) : null}
                    </div>
                    <Button
                      size="sm"
                      variant="secondary"
                      className="shrink-0"
                      disabled={busy}
                      loading={roomBusy === "record"}
                      onClick={() => toggleRecording(view)}
                    >
                      {t("monitor.stopRecord")}
                    </Button>
                  </div>
                  {pending ? (
                    <div className="border-t border-rec/15 bg-warn/5 px-3 py-2 text-caption leading-4">
                      <div className="text-warn">{t("monitor.savedNextReconnect")}</div>
                      <div className="mt-0.5 text-ink-soft">
                        {t("monitor.pendingSummary", { summary: pendingSummary })}
                      </div>
                    </div>
                  ) : null}
                  <div className="flex items-center gap-2 border-t border-rec/15 px-3 py-2">
                    <span className="shrink-0 text-caption text-faint">{t("monitor.recordingFile")}</span>
                    <span
                      className="min-w-0 flex-1 truncate text-right text-caption text-ink-soft"
                      title={recording.filePath}
                    >
                      {recordingFile || "—"}
                    </span>
                    <button
                      type="button"
                      onClick={() => void revealSession(recording.sessionId)}
                      aria-label={t("monitor.reveal")}
                      title={t("monitor.reveal")}
                      className="focus-ring flex h-7 w-7 shrink-0 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink"
                    >
                      <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
                        <path
                          d="M1.8 4.6a1 1 0 0 1 1-1h3l1.4 1.5h5a1 1 0 0 1 1 1v5.7a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1V4.6Z"
                          strokeLinejoin="round"
                        />
                      </svg>
                    </button>
                  </div>
                  <RecordingUsageRows sessionId={recording.sessionId} />
                </div>
              </>
            ) : null}

            {panelReportLines.length > 0 ? (
              <>
                {!recording ? (
                  <h3 className="mt-5 text-caption font-medium text-muted">{t("monitor.lastRecorded")}</h3>
                ) : null}
                <RecordingReportNotice report={panelReport} variant="light" detail className="mt-2" />
              </>
            ) : null}

            <h3 className="mt-5 flex items-center gap-1 text-caption font-medium text-muted">
              {t("monitor.monitoring")}
              <InfoTip content={t("monitor.tip.monitoring")} />
            </h3>
            <div className="mt-2 overflow-hidden rounded-card border border-line">
              <div className="flex items-center gap-3 px-3 py-2.5">
                <div className="min-w-0 flex-1">
                  <div className="text-body text-ink-soft">{t("monitor.autoRecord")}</div>
                  <p className="mt-0.5 text-caption leading-4 text-faint">{t("monitor.tipAuto")}</p>
                </div>
                <Switch
                  checked={room.autoRecord}
                  disabled={busy || room.monitorPaused}
                  onChange={(next) =>
                    void run(room.id, async () => {
                      await roomSetAutoRecord(room.id, next);
                      notify.success(
                        next
                          ? t("monitor.autoRecordEnabled")
                          : t(isRecording ? "monitor.autoRecordDisabledRecording" : "monitor.autoRecordDisabled"),
                      );
                    })
                  }
                  label={t("monitor.autoRecord")}
                />
              </div>
              <div className="flex items-center gap-3 border-t border-line px-3 py-2.5">
                <div className="min-w-0 flex-1">
                  <div className="text-body text-ink-soft">{t("monitor.addMonitor")}</div>
                  <p className="mt-0.5 text-caption leading-4 text-faint">
                    {room.monitorPaused
                      ? isRecording
                        ? t("monitor.pausedRecordingHint")
                        : t("monitor.statusPaused")
                      : t("monitor.addMonitorHint")}
                  </p>
                </div>
                <Switch
                  checked={!room.monitorPaused}
                  disabled={busy}
                  onChange={(next) => toggleMonitor(view, !next)}
                  label={t("monitor.addMonitor")}
                />
              </div>
              <div className="flex items-center gap-3 border-t border-line px-3 py-2">
                <span className="shrink-0 text-caption text-faint">{t("monitor.lastChecked")}</span>
                <span
                  className="min-w-0 flex-1 truncate text-right text-body text-ink-soft"
                  title={room.lastCheckedAt ? datetime(room.lastCheckedAt) : undefined}
                >
                  {room.lastCheckedAt ? timeAgo(room.lastCheckedAt, locale) : "—"}
                </span>
              </div>
              {view.soopAccess && <div className="border-t border-line px-3 py-2">
                <SoopAccess access={view.soopAccess} />
              </div>}
              <MonitorDiagnostics
                roomId={room.id}
                roomLabel={`${room.hostName || room.roomKey} · ${
                  titleMissing ? t("monitor.titleMissing") : room.title || room.roomKey
                }`}
                lastCheckedAt={room.lastCheckedAt}
                error={view.error}
                specEntry={panelSpecEntry}
                targetQualityEntry={{
                  label: t("monitor.targetQuality"),
                  value: panelTargetQuality,
                }}
                reportLines={panelReportLines}
                onCopy={(text) => void copyText(text)}
              />
            </div>

            <h3 className="mt-5 text-caption font-medium text-muted">{t("monitor.roomInfo")}</h3>
            <div className="mt-2 overflow-hidden rounded-card border border-line">
              {[
                { label: t("monitor.colArea"), value: room.areaName ?? "—" },
                { label: t("monitor.statOnline"), value: room.online ? compactNumber(room.online, locale) : "—" },
                {
                  label: t("monitor.colQuality"),
                  value: panelTargetQuality,
                },
                panelSpecEntry,
                {
                  label: t("monitor.actualCodec"),
                  value: recording ? actualCodecLabel : "—",
                },
                {
                  label: t("monitor.actualSourceFormat"),
                  value: recording ? actualFormatLabel : "—",
                },
                {
                  label: t("monitor.nextRecordPreference"),
                  value: savedPreferenceLabel,
                },
                {
                  label: t("monitor.lineEstimateLabel"),
                  value: previewLineLabel,
                },
                { label: t("monitor.detailRecorded"), value: recordedLabel },
              ].map((item, index) => (
                <div
                  key={item.label}
                  className={cx("flex items-start gap-3 px-3 py-2", index > 0 && "border-t border-line")}
                >
                  <span className="w-[88px] shrink-0 text-caption text-faint">{item.label}</span>
                  <span
                    className="min-w-0 flex-1 break-words text-right text-body text-ink-soft"
                    title={item.value}
                  >
                    {item.value}
                  </span>
                </div>
              ))}
              <div className="flex items-center gap-2 border-t border-line px-3 py-2">
                <span className="w-[72px] shrink-0 text-caption text-faint">{t("monitor.lastRecorded")}</span>
                <span className="min-w-0 flex-1 truncate text-right text-body text-ink-soft">{lastLabel}</span>
                {last ? (
                  <button
                    type="button"
                    onClick={() => void revealSession(last.id)}
                    aria-label={t("monitor.reveal")}
                    title={t("monitor.reveal")}
                    className="focus-ring flex h-7 w-7 shrink-0 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink"
                  >
                    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
                      <path
                        d="M1.8 4.6a1 1 0 0 1 1-1h3l1.4 1.5h5a1 1 0 0 1 1 1v5.7a1 1 0 0 1-1 1h-9a1 1 0 0 1-1-1V4.6Z"
                        strokeLinejoin="round"
                      />
                    </svg>
                  </button>
                ) : null}
              </div>
            </div>

            <h3 className="mt-5 flex items-center gap-1 text-caption font-medium text-muted">
              {t("monitor.recordingStats")}
              <InfoTip content={t("monitor.tip.recordingStats")} />
            </h3>
            <div className="mt-2 overflow-hidden rounded-card border border-line">
              <div className="flex items-center gap-3 px-3 py-2">
                <span className="w-[72px] shrink-0 text-caption text-faint">{t("monitor.totalDuration")}</span>
                <span className="min-w-0 flex-1 truncate text-right text-body text-ink-soft">
                  {drawerSummary ? recordedClock(drawerSummary.totalDurationMs) : "—"}
                </span>
              </div>
              <div className="flex items-center gap-3 border-t border-line px-3 py-2">
                <span className="w-[72px] shrink-0 text-caption text-faint">{t("monitor.averageDuration")}</span>
                <span className="min-w-0 flex-1 truncate text-right text-body text-ink-soft">
                  {drawerSummary && drawerSummary.total > 0
                    ? recordedClock(Math.round(drawerSummary.totalDurationMs / drawerSummary.total))
                    : "—"}
                </span>
              </div>
              <div className="flex items-center gap-3 border-t border-line px-3 py-2">
                <span className="w-[72px] shrink-0 text-caption text-faint">{t("monitor.successRate")}</span>
                <span className="min-w-0 flex-1 truncate text-right text-body text-ink-soft">
                  {drawerSummary && drawerSummary.total > 0
                    ? `${Math.round(((drawerSummary.total - drawerSummary.failedCount) / drawerSummary.total) * 100)}%`
                    : "—"}
                </span>
              </div>
              <div className="flex items-center gap-3 border-t border-line px-3 py-2">
                <span className="w-[72px] shrink-0 text-caption text-faint">{t("monitor.recent7d")}</span>
                <span className="min-w-0 flex-1 truncate text-right text-body text-ink-soft">
                  {drawerSummary
                    ? `${t("monitor.sessionCount", { n: drawerSummary.recentCount })} · ${recordedClock(drawerSummary.recentDurationMs)} · ${size(drawerSummary.recentBytes)}`
                    : "—"}
                </span>
              </div>
              <div className="flex items-center gap-3 border-t border-line px-3 py-2">
                <span className="w-[72px] shrink-0 text-caption text-faint">{t("monitor.lastResult")}</span>
                <span className="min-w-0 flex-1 truncate text-right text-body text-ink-soft">{lastResultLabel}</span>
              </div>
            </div>

            <button
              type="button"
              disabled={!onOpenRoomFiles}
              onClick={() => onOpenRoomFiles?.(view.room)}
              className="focus-ring mt-2 flex w-full items-center justify-between rounded-card border border-line px-3 py-2 text-caption text-muted transition-colors hover:border-line-strong hover:text-ink disabled:opacity-50"
            >
              <span>{t("monitor.viewFiles")}</span>
              <span aria-hidden>→</span>
            </button>

            <h3
              ref={settingsSectionRef}
              style={{ scrollMarginTop: "1rem" }}
              className="mt-5 flex items-center gap-1 text-caption font-medium text-muted"
            >
              {t("monitor.panelSettings")}
              <InfoTip content={t("monitor.tip.panelSettings")} />
            </h3>
            <div className="mt-2 overflow-hidden rounded-card border border-line">
              <div className="flex items-center gap-3 px-3 py-2">
                <span className="flex min-w-[72px] shrink-0 items-center gap-1 text-caption text-faint">
                  {t("monitor.quality")}
                  <InfoTip content={t("monitor.qualityPolicy")} field={t("monitor.quality")} />
                </span>
                <SelectMenu
                  value={String(room.recordQn)}
                  size="md"
                  disabled={busy}
                  onChange={(next) =>
                    void run(room.id, async () => {
                      await roomSetQuality(room.id, { recordQn: Number(next) });
                      if (recording) notify.success(t("monitor.savedNextReconnect"));
                    })
                  }
                  onOpenChange={(open) => {
                    if (open) void loadOptions(room.id, room.recordQn, true, true);
                  }}
                  options={qualityOptionsFor(room.id, room.recordQn, "record")}
                  className="min-w-0 flex-1 justify-between"
                />
              </div>
              {room.platform === "huya" && room.recordQn === 400 && (
                <p className="px-3 pb-2 text-caption text-faint">{t("monitor.legacyHuyaBlue")}</p>
              )}
              <div className="flex items-center gap-3 border-t border-line px-3 py-2">
                <span className="flex min-w-[72px] shrink-0 items-center gap-1 text-caption text-faint">
                  {t("monitor.viewQuality")}
                </span>
                <SelectMenu
                  value={String(room.viewQn)}
                  size="md"
                  disabled={busy}
                  onChange={(next) =>
                    void run(room.id, () => roomSetQuality(room.id, { viewQn: Number(next) }))
                  }
                  onOpenChange={(open) => {
                    if (open) void loadOptions(room.id, room.viewQn, false, true);
                  }}
                  options={qualityOptionsFor(room.id, room.viewQn, "view")}
                  className="min-w-0 flex-1 justify-between"
                />
              </div>
              <div className="flex items-center gap-3 border-t border-line px-3 py-2">
                <span className="flex min-w-[72px] shrink-0 items-center gap-1 text-caption text-faint">
                  {t("monitor.line")}
                  <InfoTip content={t(linePolicy)} field={t("monitor.line")} />
                </span>
                <SelectMenu
                  value={resolveLineValue(room.recordLine, availableLines)}
                  size="md"
                  disabled={busy}
                  onChange={(next) =>
                    void run(room.id, async () => {
                      await roomSetLine(room.id, next || null);
                      if (recording) notify.success(t("monitor.savedNextReconnect"));
                    })
                  }
                  onOpenChange={(open) => {
                    if (open) void loadOptions(room.id, room.recordQn, true, true);
                  }}
                  options={lineOptionsFor(room.recordLine, availableLines, recordLinesLoadState, autoHint)}
                  className="min-w-0 flex-1 justify-between"
                />
                <button
                  type="button"
                  onClick={() => void loadOptions(room.id, room.recordQn, true, true)}
                  disabled={lineBusy || busy}
                  aria-label={t("monitor.lineLoad")}
                  title={lineBusy ? t("common.loading") : t("monitor.lineLoad")}
                  className="focus-ring flex h-7 w-7 shrink-0 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink disabled:opacity-40"
                >
                  {lineBusy ? (
                    <span className="h-3 w-3 animate-spin rounded-full border-[1.5px] border-line-strong border-t-accent" />
                  ) : (
                    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden>
                      <path d="M13.2 8a5.2 5.2 0 1 1-1.5-3.7" strokeLinecap="round" />
                      <path d="M13.5 2.8v3.2h-3.2" strokeLinecap="round" strokeLinejoin="round" />
                    </svg>
                  )}
                </button>
              </div>
              <div className="space-y-1 border-t border-line bg-canvas/70 px-3 py-2 text-caption leading-4 text-faint">
                {lineStatusText ? (
                  <p
                    className={cx(
                      displayLineState === "load-failed" || displayLineState === "unconfirmed"
                        ? "text-warn"
                        : "text-muted",
                    )}
                  >
                    {lineStatusText}
                  </p>
                ) : null}
                <p>{t("monitor.qualityPolicy")}</p>
                <p>{t(linePolicy)}</p>
              </div>
            </div>
            {availableLines && availableLines.length === 0 ? (
              <span className="mt-2 block text-caption text-faint">{t("monitor.lineEmpty")}</span>
            ) : null}

            <RoomRules key={room.id} room={room} busy={busy} globalSplit={recordSettings} />
          </div>
        </aside>
      </div>,
      document.body,
    );
  };
  return (
    <PageShell>
      <AddRoomDialog
        open={addOpen}
        onOpenChange={setAddOpen}
        onAdded={() => load()}
      />
      {loginRoom && <SoopSignInDialog close={() => setLoginRoom(null)} onSuccess={() => {
        const view = views.find(v => v.room.id === loginRoom.id);
        if (view && !view.recording && view.room.internalRoomId === loginRoom.internalRoomId) toggleRecording(view);
      }}/>}
      {passwordRoom && <SoopRoomPassword room={passwordRoom}
        manual={retryRecording.current === passwordRoom.id}
        close={() => { retryRecording.current = null; setPasswordRoom(null); }}
        granted={retryRecording.current === passwordRoom.id
          ? () => void run(passwordRoom.id, () => recordStart(passwordRoom.id), "record")
          : undefined}/>}
      <ImportFollowsDialog
        open={importOpen}
        onOpenChange={setImportOpen}
        rooms={views}
        onImported={async () => {
          await load();
          await refreshPendingPool();
        }}
      />
      <DouyinPoolDialog
        open={poolOpen}
        onOpenChange={setPoolOpen}
        items={pendingPool}
        onChanged={refreshPendingPool}
      />

      <PageToolbar className="pt-4">
        <PageChip
          active={platform === "all" && tag === "all" && !onlyRecording}
          onClick={() => {
            setPlatform("all");
            setTag("all");
            setOnlyRecording(false);
          }}
        >
          {t("monitor.filterAll")}
          <span className="tnum ml-1.5 text-caption opacity-60">{counts.all ?? 0}</span>
        </PageChip>
        <SelectMenu
          variant="chip"
          align="start"
          active={platform !== "all"}
          value={platform}
          onChange={setPlatform}
          placeholder={platformLabel}
          disabled={platformOptions.length === 0}
          options={[
            { value: "all", label: t("monitor.allPlatforms"), hint: String(counts.all ?? 0) },
            ...platformOptions.map((item) => ({
              value: item.key,
              label: item.label,
              hint: String(item.count),
            })),
          ]}
        />
        <SelectMenu
          variant="chip"
          align="start"
          active={tag !== "all"}
          value={tag}
          onChange={setTag}
          placeholder={tagLabel}
          disabled={tagOptions.length === 0}
          options={[
            { value: "all", label: t("monitor.allTags"), hint: String(views.length) },
            ...tagOptions.map((item) => ({
              value: item.value,
              label: item.label,
              hint: String(item.count),
            })),
          ]}
        />
        <FilterChip
          active={onlyRecording}
          onClick={() => setOnlyRecording((on) => !on)}
          count={recordingCount}
        >
          {t("monitor.onlyRecording")}
        </FilterChip>
        <div className="ml-auto flex items-center gap-2">
          <PageSearch
            value={queryInput}
            onChange={changeQuery}
            placeholder={t("monitor.searchPlaceholder")}
            clearLabel={t("common.clear")}
          />
          {pendingPool.length > 0 ? (
            <Button
              size="lg"
              variant="secondary"
              onClick={() => setPoolOpen(true)}
            >
              {t("monitor.pendingPool.entry", { n: pendingPool.length })}
            </Button>
          ) : null}
          <Button
            size="lg"
            variant="secondary"
            onClick={() => setImportOpen(true)}
          >
            {t("monitor.importFollow.entry")}
          </Button>
          <Button
            size="lg"
            variant="primary"
            onClick={() => setAddOpen(true)}
          >
            <span className="text-heading leading-none">+</span>
            {t("monitor.addRoom")}
          </Button>
        </div>
      </PageToolbar>

      <div className="flex min-h-0 flex-1 flex-col">
        <div className="flex min-h-0 min-w-0 flex-1 flex-col overflow-auto">
          {loaded && views.length > 0 ? (
            <div
              className="sticky top-0 z-10 grid shrink-0 items-center border-b border-line bg-canvas px-5 py-2.5 text-caption font-medium text-muted"
              style={gridStyle}
            >
              <span />
              <SortHead
                label={t("monitor.colLive")}
                active={sort?.key === "live"}
                dir={sort?.dir ?? "asc"}
                onClick={() => toggleSort("live")}
              />
              <SortHead
                label={t("monitor.colRecord")}
                active={sort?.key === "record"}
                dir={sort?.dir ?? "asc"}
                onClick={() => toggleSort("record")}
              />
              <span>{t("monitor.colPlatform")}</span>
              <span>{t("monitor.colHost")}</span>
              <span className="pl-0.5">{t("monitor.colNote")}</span>
              <span className="pl-0.5">{t("monitor.colTags")}</span>
              <span>{t("monitor.colQuality")}</span>
              <span>{t("monitor.colDuration")}</span>
              <span className="text-right">{t("monitor.colActions")}</span>
            </div>
          ) : null}

          <div className={cx("flex-1", picked.size > 0 ? "pb-20" : "")}>
            {!loaded ? (
              <div className="flex h-full items-center justify-center gap-2 text-body text-faint">
                <span className="h-3.5 w-3.5 animate-spin rounded-full border-[1.5px] border-line-strong border-t-accent" />
                {t("common.loading")}
              </div>
            ) : loadFailed && views.length === 0 ? (
              <PageEmpty
                className="h-full"
                title={t("monitor.loadFailedTitle")}
                description={t("monitor.loadFailedBody")}
                icon={<EmptyArt kind="monitor" />}
                action={
                  <Button size="sm" variant="secondary" onClick={retryLoad}>
                    {t("common.retry")}
                  </Button>
                }
              />
            ) : views.length === 0 ? (
              <PageEmpty
                className="h-full"
                title={t("monitor.emptyTitle")}
                description={t("monitor.emptyBody")}
                icon={<EmptyArt kind="monitor" />}
              />
            ) : shown.length === 0 ? (
              <PageEmpty
                className="h-full"
                title={t("monitor.noMatch")}
                description={t("monitor.noMatchBody")}
                icon={<EmptyArt kind={query ? "search" : "filter"} />}
              />
            ) : (
              shown.map(renderRowCached)
            )}
          </div>
        </div>
        {removed.length > 0 ? (
          <button
            type="button"
            onClick={() => setRemovedOpen(true)}
            className="focus-ring flex shrink-0 items-center gap-2 border-t border-line px-5 py-2 text-left text-caption text-faint transition-colors hover:bg-raised hover:text-ink"
          >
            <span>{t("monitor.removedEntry", { n: removed.length })}</span>
            <span>{t("monitor.removedHint")}</span>
          </button>
        ) : null}
      </div>

      <Dialog open={removedOpen} onOpenChange={setRemovedOpen}>
        <DialogContent
          title={t("monitor.removedTitle")}
          description={t("monitor.removedBody")}
          size="md"
        >
          <div className="max-h-[55vh] overflow-auto">
            {removed.map((item) => (
              <div
                key={item.room.id}
                className="flex items-center gap-3 rounded-ctl px-3 py-2.5 hover:bg-raised"
              >
                <Avatar room={item.room} size={36} />
                <div className="min-w-0 flex-1">
                  <div className="truncate text-body font-medium text-ink">
                    {item.room.hostName || item.room.title || item.room.roomKey}
                  </div>
                  <div className="mt-0.5 truncate font-mono text-meta tabular-nums text-faint">
                    {t("monitor.sessionsBytes", { n: item.sessionCount, size: size(item.totalBytes) })}
                    {item.room.removedAt
                      ? " · " + t("monitor.removedAt", { time: formatWhen(item.room.removedAt) })
                      : ""}
                  </div>
                </div>
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() => {
                    setRemovedOpen(false);
                    onOpenRoomFiles?.(item.room);
                  }}
                >
                  {t("monitor.viewFiles")}
                </Button>
                <Button
                  size="sm"
                  variant="secondary"
                  disabled={removedBusy.has(item.room.id)}
                  onClick={() => void restoreRoom(item)}
                >
                  {t("monitor.restore")}
                </Button>
              </div>
            ))}
          </div>
          <div className="mt-4 flex justify-end">
            <Button size="sm" variant="ghost" onClick={() => setRemovedOpen(false)}>
              {t("monitor.close")}
            </Button>
          </div>
        </DialogContent>
      </Dialog>

      {picked.size > 0 ? (
        <div className="absolute bottom-6 left-1/2 z-40 -translate-x-1/2">
          <FloatingButtonGroup
            label={t("monitor.selectionActions")}
            variant="floating"
            size="sm"
            leading={
              <>
                {t("monitor.selectedCount", { n: picked.size })}
                <span className="ml-2 font-normal text-faint">{t("monitor.splitMode")}</span>
              </>
            }
            items={[
              {
                id: "clear",
                label: t("monitor.clearSelection"),
                onSelect: () => setPicked(new Set()),
              },
              { type: "separator", id: "selection-sep" },
              ...splitModes.map((mode) => ({
                id: mode.kind,
                label: mode.label,
                icon: <LayoutGlyph kind={mode.kind} />,
                onSelect: () => onOpenWatch?.(pickedIds, mode.kind),
              })),
            ]}
          />
        </div>
      ) : null}

      {selected ? renderPanel(selected) : null}
    </PageShell>
  );
}
