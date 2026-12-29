import Hls from "hls.js";
import { Check, ChevronDown, ChevronLeft, ChevronRight, Expand, Maximize2, Minimize2, Scan } from "lucide-react";
import { AnimatePresence, motion, useReducedMotion } from "motion/react";
import { useImperativeHandle, type Ref, useCallback, useEffect, useLayoutEffect, useRef, useState, type CSSProperties, type KeyboardEvent as ReactKeyboardEvent, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { DropdownMenu, type DropdownItem } from "../../components/arc/dropdown-menu/dropdown-menu";
import { cx } from "../../components/ui/Controls";
import { layerHandlesKey } from "../../lib/keyboard";
import { replayTime as clock } from "../media/replayChat";
import { ColumnOverlay, type ColumnMessages } from "./ColumnDanmaku";
import type { ColumnSettings } from "./columnChat";
import DanmakuSettingsPanel from "./DanmakuSettingsPanel";
import { resolveStageClickAction } from "./danmakuPanel";
import {
  placePlayerSettingsPanel,
  resolvePlayerVolumeEscape,
  resolveVolumePopoverDensity,
  selectOpenVolumeLayerOwner,
  type PlayerSettingsPanelPlacement,
} from "./playerChatInteraction";
import {
  DanmakuSwitchIcon,
  DanmakuToggleIcon,
  PauseIcon,
  PipIcon,
  PlayIcon,
  ReloadIcon,
  VolumeIcon,
} from "./PlayerIcons";
import {
  computeInitialStartPosition,
  containsSeekTarget,
  isManifestStageError,
  MANIFEST_BOOT_TIMEOUT_MS,
  manifestRetryDelayMs,
  prepareNativeReplayStart,
  prepareReplayStart,
  replayVariantStart,
  stepPlaybackWatchdog,
  type PlaybackWatchdogState,
} from "./hlsRecovery";
import { shouldIgnorePlayerHotkey } from "./playerHotkeys";
import {
  documentFullscreenElement,
  exitDocumentFullscreen,
  isInsideDocumentFullscreen,
  readVideoPlaybackQuality,
  requestDocumentFullscreen,
} from "../../lib/fullscreenCompat";
import { formatDroppedFrames, type PlayerStats } from "./playerStats";
import {
  capturePausedVideoFrameInto,
  chooseLivePlaybackEngine,
  clearPausedVideoFrame,
  createLightFallbackGuard,
  createLiveFlvLatencyState,
  hlsLightFallbackReason,
  isHevcCodecName,
  mpegtsErrorAction,
  noteLiveFlvResumeLag,
  shouldSuspendLiveFlvPause,
  stepLiveFlvLatencyCatchUp,
} from "./flvPlayback";
import {
  createMpegtsLivePlayer,
  destroyMpegtsPlayer,
  hasBasicMseFlvSupport,
  loadMpegts,
  probeMpegtsCapabilities,
  type MpegtsModule,
  type MpegtsPlayerInstance,
} from "./mpegtsPlayer";
import {
  buildLineRows,
  buildQualityMenuRows,
  clearMediaRecoveryCycle,
  createMediaRecoveryState,
  createNativeDecodeAttemptState,
  hasPresentableFirstFrame,
  hlsNetworkErrorAction,
  MEDIA_RECOVERY_DEDUPE_MS,
  NATIVE_MEDIA_ERR_DECODE,
  nativeMediaErrorAction,
  nativeRetryResumeSec,
  observeMediaRecoveryFailure,
  playbackInfoRows,
  prepareNativeDecodeAttempt,
  qualityRelationPresentation,
  scheduleNativeDecodeRetry,
  shouldShowLowerQuality,
} from "./playerPlayback";
import { preferNativeHls, videoCodecSupported } from "../../lib/codecSupport";
import { qualityShortText } from "../../lib/platformText";
import {
  ClipContinuityTracker,
  isInitialFrameAlignment,
  type ClipFinishedInfo,
  type ClipWatchUpdate,
} from "../media/clipContinuity";
import type { MediaClockBinding, WatchClockStore, WatchPlaybackState } from "./watchClock";
import type { WatchDiagnostics, WatchReloadCause } from "./watchDiagnostics";
import "./player-controls.css";

export type { PlayerStats } from "./playerStats";

export type ReplayControls = {
  paused: () => boolean;
  variantStart: (positionMs: number) => ReturnType<typeof replayVariantStart>;
  seekLocal: (positionMs: number) => boolean;
};

type Props = {
  replayControls?: Ref<ReplayControls>;
  url: string;
  /** Rust 侧下发的当前直播播放管线模式（light_flv / light_hls / ffmpeg_hls）；本地回放忽略。 */
  livePlaybackMode?: string | null;
  /** 0..1；0 表示静音。音量由外层持有，每个格子独立。 */
  volume: number;
  onVolumeChange: (volume: number) => void;
  /** 本地回放跨片段/版本保留的倍速；不传按 1 播放。 */
  playbackRate?: number;
  onPlaybackRateChange?: (rate: number) => void;
  onFatal?: (detail: string) => void;
  /** 当前媒体源首帧解码成功、确证解码失败或轻量回退时回调；仅当前源事件。 */
  onPlaybackFeedback?: (decoded: boolean, reason?: string) => void;
  /** 叠在画面上的弹幕层（由外部注入，播放器本身不关心实现）。 */
  overlay?: ReactNode | ((readPositionMs: () => number | undefined) => ReactNode);
  columnChat?: {
    settings: ColumnSettings;
    messages?: ColumnMessages;
    onAspect?: (ratio: number) => void;
  };
  danmakuEnabled?: boolean;
  danmakuToggleLabel?: string;
  /** 观看区和回放剧院由父容器管理窗口全屏，独立播放器可用 DOM 全屏。 */
  workspaceFullscreen?: { active: boolean; toggle: () => void };
  danmakuIdentityPending?: boolean;
  supportsDanmaku?: boolean;
  onToggleDanmaku?: () => void;
  /** 整段时长（毫秒）。给了才显示进度条：直播没有总时长，不给拖动。 */
  durationMs?: number;
  /** 当前窗口从整段的第几毫秒开始（滑窗回放）。 */
  startMs?: number;
  /** 后端生成的窗口长度（毫秒），用于自然播放到边界时续窗。 */
  windowMs?: number;
  /** 新窗口应该从流内第几秒开始播（不传就从头播）。 */
  startAtSec?: number;
  /** 同 URL 复用窗口时由外层递增；startAtSec 同值也能重新定位一次。 */
  seekRevision?: number;
  /** 恢复之前暂停的录像时，定位到原位置后等待用户点播放。 */
  startPaused?: boolean;
  /** 请求跳到整段的某个位置；落在窗口外由外层重开一个窗口。 */
  onSeek?: (positionMs: number, options?: { startPaused?: boolean }) => void;
  /** 仅在用户提交进度条或键盘跳转时触发，自动续窗和媒体定位回调不触发。 */
  onManualSeek?: () => void;
  /** 播放位置（相对整段开头）变化，录像回放用它驱动弹幕轨。 */
  onPositionChange?: (positionMs: number) => void;
  /** 播放/暂停状态变化，录像回放用它冻结弹幕动画。 */
  onPlayingChange?: (playing: boolean) => void;
  onSeeked?: () => void;
  /** 统计每秒更新一次；回放可在需要时接收，直播不在父层订阅以免每秒重绘。 */
  onStatsChange?: (stats: PlayerStats | null) => void;
  /** 画质菜单（直播才有）。选项由平台能力清单提供。 */
  quality?: {
    value: number;
    options: { value: number; label: string; hint?: string; disabled?: boolean }[];
    /** 首帧确认后的真实完整档名；不能从目标档位猜测。 */
    actual?: string;
    /** 底栏使用的无标签短名（已本地化、安全）。 */
    actualShort?: string;
    /** 用户所选档位的完整档名。 */
    target?: string;
    relation?: string | null;
    /** 已本地化的回退原因说明。 */
    reasonText?: string;
    /** 当前实际播放编码与封装（已本地化、安全）。 */
    codec?: string;
    format?: string;
    onChange: (value: number) => void;
  };
  /** 线路菜单：默认画质视图，线路作为二级视图。 */
  lines?: {
    value: string | null;
    options: { value: string | null; label: string; hint?: string; disabled?: boolean }[];
    /** 当前实际线路的安全展示名。 */
    actual?: string;
    /** 偏好线路退让说明（已本地化、安全）。 */
    fallbackText?: string;
    sourceHint?: string;
    onChange: (value: string | null) => void;
  };
  /** 重新解析并重连当前流；不传就只重建播放器。 */
  onReload?: () => void;
  /** 画质浮层展开时回调：外层借此按需拉线路列表。 */
  onMenuOpen?: () => void;
  /** 画面适配：contain 保留完整画面（默认），cover 铺满格子但会裁切。 */
  fit?: "contain" | "cover";
  /** 切换画面填充/适应；不传就不显示对应按钮。 */
  onToggleFit?: () => void;
  /**
   * 直播观看计时绑定（仅观看页传入）。时钟属于房间本次打开代次，播放器换源/重载
   * 只切换媒体实例代次，不重置累计值；本地录像回放不传，继续用播放位置与总时长。
   */
  watchClock?: {
    store: WatchClockStore;
    roomId: string;
    diagnostics?: WatchDiagnostics;
    reloadCause?: WatchReloadCause;
  };
  /** 剧院模式：空格/方向键/F/M/D 快捷键，视频双击全屏。多实例页面别开。 */
  hotkeys?: boolean;
  /** 本地回放会话标识；外层切换片段/版本/重新打开时更新，用于拒绝迟到事件。 */
  playbackId?: string;
  watchedPrefixMs?: number;
  /** 本地回放：连续观看范围更新或失效（range 为 null）。 */
  onWatchRange?: (update: ClipWatchUpdate) => void;
  /** 本地回放：最后窗口自然播完；只有 completed 为 true 才表示整段连续看完。 */
  onClipFinished?: (info: ClipFinishedInfo) => void;
};

const EMPTY_STATS: PlayerStats = {
  width: 0,
  height: 0,
  kbps: 0,
  dropped: 0,
  dropRate: 0,
  dropRatio: 0,
};

/** 输入法/可编辑控件里的 Escape 不归播放器浮层处理。 */
function isEditableEventTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (
    target.isContentEditable ||
    target.tagName === "INPUT" ||
    target.tagName === "TEXTAREA" ||
    target.tagName === "SELECT"
  ) {
    return true;
  }
  return target.closest('[contenteditable="true"]') !== null;
}

type PlayerButtonProps = {
  children: ReactNode;
  label: string;
  title?: string;
  active?: boolean;
  disabled?: boolean;
  size?: "sm" | "md";
  tone?: "default" | "danger";
  activeAppearance?: "plate" | "icon";
  buttonRef?: Ref<HTMLButtonElement>;
  onClick?: () => void;
  className?: string;
};

/** B 站式播放器图标按钮：30px 命中区、白色图标、浅色 hover 底。 */
export function PlayerButton({
  children,
  label,
  title,
  active,
  disabled,
  size = "sm",
  tone = "default",
  activeAppearance = "plate",
  buttonRef,
  onClick,
  className,
}: PlayerButtonProps) {
  return (
    <button
      ref={buttonRef}
      type="button"
      onClick={onClick}
      aria-label={label}
      title={title ?? label}
      aria-pressed={active}
      disabled={disabled}
      className={cx(
        "focus-ring pointer-events-auto relative flex shrink-0 items-center justify-center rounded-ctl transition-colors duration-150",
        size === "md" ? "h-9 w-9" : "h-[30px] w-[30px]",
        tone === "danger"
          ? "text-white/90 hover:bg-rec/15 hover:text-rec"
          : "text-white/90 hover:bg-white/10 hover:text-white",
        active &&
          (activeAppearance === "plate"
            ? "bg-accent/20 text-white shadow-[var(--shadow-player-inset)]"
            : "text-white"),
        disabled && "cursor-not-allowed opacity-40 hover:bg-transparent hover:text-white/90",
        className,
      )}
    >
      {children}
    </button>
  );
}

type VolumeSliderProps = {
  volume: number;
  onChange: (volume: number) => void;
  label: string;
};

/** B 站式竖向音量滑杆：2px 轨道、4px 已填充段、12px 圆形滑块。 */
function VolumeSlider({ volume, onChange, label }: VolumeSliderProps) {
  const value = Math.min(1, Math.max(0, volume));
  const setFrom = (element: HTMLElement, clientY: number) => {
    const rect = element.getBoundingClientRect();
    if (!rect.height) return;
    onChange(Math.min(1, Math.max(0, 1 - (clientY - rect.top) / rect.height)));
  };
  const onKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    const jumps: Record<string, number> = {
      ArrowUp: value + 0.05,
      ArrowRight: value + 0.05,
      ArrowDown: value - 0.05,
      ArrowLeft: value - 0.05,
      PageUp: value + 0.2,
      PageDown: value - 0.2,
      Home: 0,
      End: 1,
    };
    if (!(event.key in jumps)) return;
    event.preventDefault();
    onChange(Math.min(1, Math.max(0, jumps[event.key])));
  };
  return (
    <div
      className="hv-volume"
      role="slider"
      tabIndex={0}
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round(value * 100)}
      aria-valuetext={`${Math.round(value * 100)}%`}
      aria-orientation="vertical"
      style={{ "--level": `${value * 100}%` } as CSSProperties}
      onPointerDown={(event) => {
        event.currentTarget.setPointerCapture(event.pointerId);
        setFrom(event.currentTarget, event.clientY);
      }}
      onPointerMove={(event) => {
        if (event.currentTarget.hasPointerCapture(event.pointerId)) setFrom(event.currentTarget, event.clientY);
      }}
      onPointerUp={(event) => {
        if (event.currentTarget.hasPointerCapture(event.pointerId)) event.currentTarget.releasePointerCapture(event.pointerId);
      }}
      onKeyDown={onKeyDown}
    >
      <div className="hv-volume__rail" />
      <div className="hv-volume__fill" />
      <div className="hv-volume__thumb" />
    </div>
  );
}

export default function Player({
  replayControls,
  url,
  livePlaybackMode,
  volume,
  onVolumeChange,
  playbackRate = 1,
  onPlaybackRateChange,
  onFatal,
  onPlaybackFeedback,
  overlay,
  columnChat,
  danmakuEnabled = true,
  danmakuToggleLabel,
  workspaceFullscreen,
  danmakuIdentityPending = false,
  supportsDanmaku = true,
  onToggleDanmaku,
  durationMs,
  startMs = 0,
  windowMs,
  startAtSec,
  seekRevision,
  startPaused = false,
  onSeek,
  onManualSeek,
  onPositionChange,
  onPlayingChange,
  onSeeked,
  onStatsChange,
  quality,
  lines,
  onReload,
  onMenuOpen,
  fit = "contain",
  onToggleFit,
  watchClock,
  hotkeys = false,
  playbackId = "",
  watchedPrefixMs = 0,
  onWatchRange,
  onClipFinished,
}: Props) {
  const { t } = useTranslation();
  const reducedMotion = useReducedMotion() ?? false;
  const videoRef = useRef<HTMLVideoElement | null>(null);
  const shellRef = useRef<HTMLDivElement | null>(null);
  const hlsRef = useRef<Hls | null>(null);
  const mpegtsRef = useRef<MpegtsPlayerInstance | null>(null);
  const mpegtsSuspendedRef = useRef(false);
  const pausedFrameCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const pausedFrameActiveRef = useRef(false);
  const [hasPausedFrame, setHasPausedFrame] = useState(false);
  const clearPausedFrame = useCallback(() => {
    clearPausedVideoFrame(pausedFrameCanvasRef.current);
    if (pausedFrameActiveRef.current) {
      pausedFrameActiveRef.current = false;
      setHasPausedFrame(false);
    }
  }, []);
  const liveKbpsRef = useRef(0);
  const mpegtsDecodeRecoveriesRef = useRef({ url: "", used: 0 });
  const lightFallbackGuardRef = useRef(createLightFallbackGuard());
  // 卡死时的自救次数：先整体重载播放器，仍不行才交给用户点重试。
  const reloadsRef = useRef(0);
  // 点播卡死触发重载时记住当前播放秒数，避免重载后倒退回窗口起点。
  const resumeAtSecRef = useRef<number | null>(null);
  const [reloadKey, setReloadKey] = useState(0);
  // 回调放在 ref 里：外层每次渲染都会传新函数，不能让它触发 hls 重建。
  const fatalRef = useRef(onFatal);
  fatalRef.current = onFatal;
  const onReloadRef = useRef(onReload);
  onReloadRef.current = onReload;
  const playbackFeedbackRef = useRef(onPlaybackFeedback);
  playbackFeedbackRef.current = onPlaybackFeedback;

  // 当前媒体源身份：url 或本地重载次数变化都会生成新 token，旧源的迟到事件直接丢弃。
  const sourceKey = url + "\u0000" + reloadKey;
  const sourceRef = useRef<{ key: string; token: number }>({ key: sourceKey, token: 1 });
  if (sourceRef.current.key !== sourceKey) {
    sourceRef.current = { key: sourceKey, token: sourceRef.current.token + 1 };
  }
  const sourceToken = sourceRef.current.token;
  const [confirmedSourceToken, setConfirmedSourceToken] = useState<number | null>(null);
  const frameConfirmed = confirmedSourceToken === sourceToken;
  const frameConfirmedRef = useRef(false);
  frameConfirmedRef.current = frameConfirmed;
  const feedbackStateRef = useRef({ token: 0, decodedSent: false, failureSent: false });
  const qualityMenuRef = useRef<HTMLDivElement | null>(null);
  const previousLineModeRef = useRef(false);
  const nativeDecodeAttemptsRef = useRef(createNativeDecodeAttemptState());

  const notifyPlaybackFeedback = useCallback(
    (decoded: boolean, token: number, reason?: string) => {
      if (sourceRef.current.token !== token) return;
      if (feedbackStateRef.current.token !== token) {
        feedbackStateRef.current = { token, decodedSent: false, failureSent: false };
      }
      const feedback = feedbackStateRef.current;
      if (decoded) {
        if (feedback.decodedSent || feedback.failureSent) return;
        feedback.decodedSent = true;
      } else {
        if (reason?.startsWith("light_")) {
          if (!lightFallbackGuardRef.current.claim(token)) return;
          feedback.failureSent = true;
        } else {
          if (feedback.failureSent) return;
          feedback.failureSent = true;
        }
      }
      playbackFeedbackRef.current?.(decoded, reason);
    },
    [],
  );

  const [playing, setPlaying] = useState(false);
  const [stats, setStats] = useState<PlayerStats>(EMPTY_STATS);
  const statsRef = useRef<PlayerStats>(EMPTY_STATS);
  const statsChangeRef = useRef(onStatsChange);
  statsChangeRef.current = onStatsChange;
  // 首帧出画时立刻同步视频尺寸，避免 stats.width === 0 的缓冲遮罩多挡最多 1 秒。
  const syncVideoDimensions = useCallback(() => {
    const video = videoRef.current;
    if (!video) return;
    const width = video.videoWidth;
    const height = video.videoHeight;
    const current = statsRef.current;
    if (current.width === width && current.height === height) return;
    const next = { ...current, width, height };
    statsRef.current = next;
    setStats(next);
    statsChangeRef.current?.(next);
  }, []);
  const confirmPresentedFrame = useCallback(
    (video: HTMLVideoElement | null, token: number) => {
      if (!video || sourceRef.current.token !== token) return;
      if (!hasPresentableFirstFrame(video)) return;
      syncVideoDimensions();
      setConfirmedSourceToken((prev) => (prev === token ? prev : token));
      notifyPlaybackFeedback(true, token);
    },
    [notifyPlaybackFeedback, syncVideoDimensions],
  );
  // 丢帧数与总帧数都是累计值；保存上一秒采样，换算成每秒增量与窗口占比。
  const lastQualityRef = useRef<{ dropped: number; total: number; at: number } | null>(null);
  useEffect(() => () => statsChangeRef.current?.(null), []);
  // 只接收当前源可呈现的帧。换档或转屏时让短暂的中间尺寸稳定后再调整布局。
  const onAspect = columnChat?.onAspect;
  const aspect = frameConfirmed && stats.width && stats.height ? stats.width / stats.height : 0;
  useEffect(() => {
    if (!aspect || !onAspect) return;
    const timer = window.setTimeout(() => onAspect(aspect), 300);
    return () => window.clearTimeout(timer);
  }, [onAspect, aspect, sourceToken]);

  // 视频按 object-contain 居中，黑边不属于画面。
  const [box, setBox] = useState<{ left: number; top: number; width: number; height: number } | null>(null);
  // 点播（回放）才有进度条；拖动时先用 scrubMs 显示预览位置，松手再决定要不要换窗口。
  const vod = durationMs !== undefined && durationMs > 0;
  // 仅直播且有明确编码依据时，MSE 不支持而原生 HLS 支持才改走原生路径；放在 ref 里，
  // 避免语言或菜单刷新触发媒体 effect 重建。回放保持原有 HLS.js / 原生分支。
  const preferNativeLiveRef = useRef(false);
  preferNativeLiveRef.current = !vod && preferNativeHls(quality?.codec);
  const livePlaybackModeRef = useRef<string | null | undefined>(livePlaybackMode);
  livePlaybackModeRef.current = livePlaybackMode;
  const liveCodecRef = useRef<string | undefined>(quality?.codec);
  liveCodecRef.current = quality?.codec;
  // 可验证编码不支持是解码失败的明确证据之一（能力探测仍由 B3 统一负责）。
  const codecUnsupportedRef = useRef(false);
  codecUnsupportedRef.current =
    Boolean(quality?.codec) && !videoCodecSupported(quality?.codec);
  // 本地回放连续观看追踪与事件回调。仅 vod 路径触发，直播逻辑完全不走这里。
  const continuityRef = useRef<ClipContinuityTracker | null>(null);
  if (!continuityRef.current) continuityRef.current = new ClipContinuityTracker();
  const continuityCallbacksRef = useRef({ onWatchRange, onClipFinished });
  continuityCallbacksRef.current = { onWatchRange, onClipFinished };
  const playbackIdRef = useRef(playbackId);
  playbackIdRef.current = playbackId;
  const localMetaRef = useRef({ vod, durationMs: durationMs ?? 0, startMs });
  localMetaRef.current = { vod, durationMs: durationMs ?? 0, startMs };
  // 媒体初始化/程序化定位也会触发 seeking/seeked，不能当成用户跳转打断连续观看。
  const initialSeekGuardRef = useRef(false);
  const programmaticSeekTargetRef = useRef<number | null>(null);
  const emitWatchUpdate = (update: ClipWatchUpdate) => {
    if (!localMetaRef.current.vod) return;
    continuityCallbacksRef.current.onWatchRange?.(update);
  };
  const watchClockStore = watchClock?.store;
  const watchRoomId = watchClock?.roomId;
  const hasWatchClock = Boolean(watchClockStore && watchRoomId);
  const initialWatchElapsedSec = hasWatchClock
    ? Math.round((watchClockStore?.get(watchRoomId ?? "")?.elapsedMs() ?? 0) / 1000)
    : 0;
  const watchClockRef = useRef(watchClock);
  watchClockRef.current = watchClock;
  const clockBindingRef = useRef<MediaClockBinding | null>(null);
  const liveShownSecRef = useRef(initialWatchElapsedSec);
  const lastVideoSampleRef = useRef<{ mediaSec: number; rate: number }>({ mediaSec: 0, rate: 1 });
  const pendingReloadCauseRef = useRef<WatchReloadCause | null>(null);
  const lastBindRef = useRef<{ url: string; reloadKey: number } | null>(null);
  // HLS 的媒体时长可能因关键帧闭合比名义窗口多 1–2 秒；但渐进切片初期
  // duration 可能只有几秒，部分封装也可能略短于 180s。取名义窗口与实际
  // duration 的较大值：既允许 GOP 溢出消除尾部冻结/重播，又避免初期倒退
  // 或短窗续窗命中后端 contains() 原窗口导致永久卡死。
  const [mediaDuration, setMediaDuration] = useState(0);
  const windowEndMs = Math.min(
    vod ? durationMs : Infinity,
    windowMs && windowMs > 0
      ? startMs + Math.max(windowMs, mediaDuration * 1000)
      : Infinity,
  );
  const [positionMs, setPositionMs] = useState(startMs + (startAtSec ?? 0) * 1000);
  const [scrubMs, setScrubMs] = useState<number | null>(null);
  // 正在拖进度条期间，窗口内上一次 seek 的延迟 seeked 事件不能清掉 scrubMs，
  // 否则用户从窗口内连续拖向窗口外时滑块会弹回并吞掉跨窗跳转。
  const scrubbingRef = useRef(false);
  // 控制条：音量滑杆展开、观看时长（对齐 B 站直播控制条的信息位）。
  const [volOpen, setVolOpen] = useState(false);
  const [fallbackElapsed, setFallbackElapsed] = useState(0);
  const [liveElapsedMs, setLiveElapsedMs] = useState(initialWatchElapsedSec * 1000);
  const [prefsOpen, setPrefsOpen] = useState(false);
  // B 站式自动隐藏：移动时出现，静止约 2.8s 后收起；面板/菜单打开时保持显示。
  const [chromeVisible, setChromeVisible] = useState(false);
  const [qualityOpen, setQualityOpen] = useState(false);
  // 画质菜单默认展示画质列表，线路作为二级视图单独展开。
  const [lineMode, setLineMode] = useState(false);
  // 播放信息按需展开，不参与选档也不触发重新取流。
  const [detailsOpen, setDetailsOpen] = useState(false);
  const [domFullscreenActive, setFullscreenActive] = useState(false);
  const chromeTimer = useRef<number | undefined>(undefined);
  const wakeChrome = () => {
    setChromeVisible(true);
    window.clearTimeout(chromeTimer.current);
    chromeTimer.current = window.setTimeout(() => setChromeVisible(false), 2800);
  };
  const hideChrome = () => {
    window.clearTimeout(chromeTimer.current);
    setChromeVisible(false);
  };
  useEffect(() => () => window.clearTimeout(chromeTimer.current), []);

  useEffect(() => {
    const syncFullscreen = () =>
      setFullscreenActive(isInsideDocumentFullscreen(shellRef.current));
    document.addEventListener("fullscreenchange", syncFullscreen);
    document.addEventListener("webkitfullscreenchange", syncFullscreen);
    syncFullscreen();
    return () => {
      document.removeEventListener("fullscreenchange", syncFullscreen);
      document.removeEventListener("webkitfullscreenchange", syncFullscreen);
    };
  }, []);
  const fullscreenActive = workspaceFullscreen?.active ?? domFullscreenActive;
  const portalContainer = domFullscreenActive ? shellRef.current : null;
  // 交互增强（音量 Esc 分层、设置浮层 portal、矮格音量紧凑）只作用于直播工作区。
  const inWorkspace = !!workspaceFullscreen;
  const liveWorkspace = inWorkspace && !vod;
  const chromeShown = chromeVisible || volOpen || prefsOpen || qualityOpen;
  const volumeWrapperRef = useRef<HTMLDivElement | null>(null);
  const volumePopoverRef = useRef<HTMLDivElement | null>(null);
  const volumeSuppressFocusRef = useRef(false);
  const settingsLayerRef = useRef<HTMLDivElement | null>(null);
  const settingsButtonRef = useRef<HTMLButtonElement | null>(null);
  const settingsEscapeCloseRef = useRef(false);
  const volOpenRef = useRef(volOpen);
  volOpenRef.current = volOpen;
  const prefsOpenRef = useRef(prefsOpen);
  prefsOpenRef.current = prefsOpen;
  const qualityOpenRef = useRef(qualityOpen);
  qualityOpenRef.current = qualityOpen;
  const [settingsPlacement, setSettingsPlacement] = useState<PlayerSettingsPanelPlacement | null>(null);
  const measureSettingsPlacement = () => {
    const shell = shellRef.current;
    if (!shell) return null;
    const rect = shell.getBoundingClientRect();
    const appShell = domFullscreenActive ? null : shell.closest<HTMLElement>("[data-app-shell]");
    const headerRect = appShell?.querySelector<HTMLElement>(":scope > header")?.getBoundingClientRect();
    const topInset = headerRect && headerRect.height > 0 ? headerRect.bottom : 0;
    return placePlayerSettingsPanel({
      shell: { left: rect.left, top: rect.top, width: rect.width, height: rect.height },
      viewport: { width: window.innerWidth, height: window.innerHeight },
      topInset,
    });
  };
  // 直播间面板或其他格子接管交互前先收起当前设置，避免两个独立弹层互相阻挡 Esc。
  useEffect(() => {
    if (!inWorkspace || !prefsOpen) return;
    const dismissOutside = (event: MouseEvent) => {
      const target = event.target;
      if (!(target instanceof Element)) return;
      if (settingsLayerRef.current?.contains(target)) return;
      // 触发按钮的再次点击由它自己的 onClick 切换，避免捕获阶段先关又重开。
      if (settingsButtonRef.current?.contains(target)) return;
      if (target.closest('[role="listbox"],[role="menu"]')) return;
      setPrefsOpen(false);
    };
    document.addEventListener("click", dismissOutside, true);
    return () => document.removeEventListener("click", dismissOutside, true);
  }, [inWorkspace, prefsOpen]);
  // 直播小格的设置经 portal 固定到观看区可见位置；尺寸/全屏变化时重新夹取。
  useLayoutEffect(() => {
    if (!liveWorkspace || !prefsOpen) {
      setSettingsPlacement(null);
      return;
    }
    const shell = shellRef.current;
    if (!shell) return;
    const update = () => setSettingsPlacement(measureSettingsPlacement());
    update();
    const viewport = window.visualViewport;
    window.addEventListener("resize", update);
    viewport?.addEventListener("resize", update);
    document.addEventListener("fullscreenchange", update);
    document.addEventListener("webkitfullscreenchange", update);
    let observer: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      observer = new ResizeObserver(update);
      observer.observe(shell);
    }
    return () => {
      window.removeEventListener("resize", update);
      viewport?.removeEventListener("resize", update);
      document.removeEventListener("fullscreenchange", update);
      document.removeEventListener("webkitfullscreenchange", update);
      observer?.disconnect();
    };
  }, [liveWorkspace, prefsOpen, domFullscreenActive]);
  // 弹幕设置经 Esc 关闭后，若焦点随面板卸载落到 body，则回到设置触发按钮；
  // 外部点击关闭不抢焦点，本列正在阅读时由历史层布局效应优先接收焦点。
  useLayoutEffect(() => {
    if (prefsOpen || !settingsEscapeCloseRef.current) return;
    settingsEscapeCloseRef.current = false;
    const active = document.activeElement;
    if (!active || active === document.body) settingsButtonRef.current?.focus({ preventScroll: true });
  }, [prefsOpen]);
  // 音量浮层在直播工作区优先消耗一次 Esc：先收音量并恢复本列历史阅读层，
  // 阅读退出与全屏退出仍由 WatchPage 的 window 冒泡分层继续处理。
  useEffect(() => {
    if (!liveWorkspace) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || !volOpenRef.current) return;
      const result = resolvePlayerVolumeEscape({
        key: event.key,
        liveWorkspace: true,
        volumeOpen: true,
        higherLayer: prefsOpenRef.current || qualityOpenRef.current || layerHandlesKey(event),
        composing: event.isComposing || event.keyCode === 229,
        editable: isEditableEventTarget(event.target) || isEditableEventTarget(document.activeElement),
        defaultPrevented: event.defaultPrevented,
        metaKey: event.metaKey,
        ctrlKey: event.ctrlKey,
        altKey: event.altKey,
      });
      if (result !== "close-volume") return;
      const layer = volumeWrapperRef.current;
      if (!layer) return;
      const layers = Array.from(
        document.querySelectorAll<HTMLElement>('[data-player-volume][data-volume-open="true"]'),
      );
      const owner = selectOpenVolumeLayerOwner(
        layers,
        (candidate) => Boolean(document.activeElement && candidate.contains(document.activeElement)),
        (candidate) => {
          try {
            return candidate.matches(":hover");
          } catch {
            return false;
          }
        },
      );
      if (owner !== layer) return;
      event.preventDefault();
      event.stopPropagation();
      event.stopImmediatePropagation();
      const active = document.activeElement;
      const restoreFocus = Boolean(
        volumePopoverRef.current && active && volumePopoverRef.current.contains(active),
      );
      volOpenRef.current = false;
      setVolOpen(false);
      if (restoreFocus) {
        // 关闭后焦点回到音量按钮；抑制这次聚焦重新触发 onFocusCapture 打开浮层。
        volumeSuppressFocusRef.current = true;
        layer.querySelector<HTMLButtonElement>(".player-controls__button")?.focus({ preventScroll: true });
        volumeSuppressFocusRef.current = false;
      }
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [liveWorkspace]);
  const startAtRef = useRef(startAtSec ?? 0);
  startAtRef.current = startAtSec ?? 0;
  // HLS 切源时 currentTime 会先返回 0，再应用起播偏移。只有用户回拖才播放预留的前段。
  const seekFloorRef = useRef(startAtRef.current);
  const replayStartRef = useRef<ReturnType<
    typeof prepareReplayStart | typeof prepareNativeReplayStart
  > | null>(null);
  const readPositionMs = (video = videoRef.current) => {
    if (!video || video !== videoRef.current || video.readyState < 1) return undefined;
    if (replayStartRef.current && !replayStartRef.current.aligned()) return undefined;
    if (!video.seeking) seekFloorRef.current = Math.max(seekFloorRef.current, video.currentTime);
    return Math.min(windowEndMs, startMs + seekFloorRef.current * 1000);
  };

  // 量出画面在容器里的实际矩形（含 16:9 黑边），供弹幕层与进度条对齐。
  useEffect(() => {
    const shell = shellRef.current;
    const video = videoRef.current;
    if (!shell || !video) return;
    const measure = () => {
      const cw = shell.clientWidth;
      const ch = shell.clientHeight;
      if (liveWorkspace && ch > 0) shell.dataset.volumeDensity = resolveVolumePopoverDensity(ch);
      else delete shell.dataset.volumeDensity;
      if (!cw || !ch) return;
      // 铺满模式没有黑边，弹幕直接铺满整个格子。
      if (fit === "cover") {
        setBox({ left: 0, top: 0, width: cw, height: ch });
        return;
      }
      const vw = video.videoWidth;
      const vh = video.videoHeight;
      if (!vw || !vh) return;
      const scale = Math.min(cw / vw, ch / vh);
      const width = Math.round(vw * scale);
      const height = Math.round(vh * scale);
      setBox({ left: Math.round((cw - width) / 2), top: Math.round((ch - height) / 2), width, height });
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(shell);
    video.addEventListener("loadedmetadata", measure);
    video.addEventListener("resize", measure);
    return () => {
      observer.disconnect();
      video.removeEventListener("loadedmetadata", measure);
      video.removeEventListener("resize", measure);
    };
  }, [url, reloadKey, fit, liveWorkspace]);

  const volumeRef = useRef(volume);
  volumeRef.current = volume;
  // 起播瞬间先静音：未静音的 play() 会被浏览器自动播放策略拒绝，
  // 表现就是"一直缓冲"。起播成功后再把音量恢复回去。
  const startingRef = useRef(false);
  // 起播代数：换源/重起播后，旧 video.play() 的迟到回调或拒绝必须被忽略。
  const playGenRef = useRef(0);

  const playingChangeRef = useRef(onPlayingChange);
  playingChangeRef.current = onPlayingChange;
  const playbackRateChangeRef = useRef(onPlaybackRateChange);
  playbackRateChangeRef.current = onPlaybackRateChange;

  const startPausedRef = useRef(startPaused);
  startPausedRef.current = startPaused;

  const startPlayback = (video: HTMLVideoElement, paused = startPausedRef.current) => {
    const gen = ++playGenRef.current;
    if (paused) return;
    startingRef.current = true;
    video.muted = true;
    void video
      .play()
      .then(() => {
        if (gen !== playGenRef.current || video !== videoRef.current) return;
        startingRef.current = false;
        video.muted = volumeRef.current === 0;
        video.volume = volumeRef.current;
      })
      .catch(() => {
        if (gen !== playGenRef.current || video !== videoRef.current) return;
        startingRef.current = false;
        // 自动播放被拒绝时 volume/muted 可能已被新 <video> 重置；还原到
        // 用户设置，避免手动点播时 100% 爆音或静音卡死。
        video.muted = volumeRef.current === 0;
        video.volume = volumeRef.current;
        setPlaying(false);
        playingChangeRef.current?.(false);
      });
  };

  const readVideoRate = (video: HTMLVideoElement) =>
    Number.isFinite(video.playbackRate) && video.playbackRate > 0 ? video.playbackRate : 1;

  const rememberVideoSample = (video?: HTMLVideoElement | null) => {
    const target = video ?? videoRef.current;
    if (!target) return lastVideoSampleRef.current;
    const sample = {
      mediaSec: Number.isFinite(target.currentTime) ? Math.max(0, target.currentTime) : 0,
      rate: readVideoRate(target),
    };
    lastVideoSampleRef.current = sample;
    return sample;
  };

  const syncLiveElapsedDisplay = (force = false) => {
    const binding = clockBindingRef.current;
    if (!binding) return;
    const seconds = Math.max(
      liveShownSecRef.current,
      Math.round(binding.room.elapsedMs() / 1000),
    );
    if (force || seconds !== liveShownSecRef.current) {
      liveShownSecRef.current = seconds;
      setLiveElapsedMs(seconds * 1000);
    }
  };

  const reportClockState = (state: WatchPlaybackState, video?: HTMLVideoElement | null) => {
    const watch = watchClockRef.current;
    const binding = clockBindingRef.current;
    if (!watch?.diagnostics || !binding) return;
    const target = video ?? videoRef.current;
    watch.diagnostics.recordState({
      roomId: watch.roomId,
      openGeneration: binding.openGeneration,
      mediaGeneration: binding.mediaGeneration,
      state,
      mediaPosMs: target && Number.isFinite(target.currentTime) ? target.currentTime * 1000 : 0,
      elapsedMs: binding.room.elapsedMs(),
    });
  };

  const reportClockRecovery = (
    cause: WatchReloadCause,
    video?: HTMLVideoElement | null,
  ) => {
    const watch = watchClockRef.current;
    const binding = clockBindingRef.current;
    if (!watch?.diagnostics || !binding) return;
    const target = video ?? videoRef.current;
    watch.diagnostics.recordRecovery({
      roomId: watch.roomId,
      openGeneration: binding.openGeneration,
      mediaGeneration: binding.mediaGeneration,
      cause,
      state: binding.room.getState(),
      mediaPosMs: target && Number.isFinite(target.currentTime) ? target.currentTime * 1000 : 0,
      elapsedMs: binding.room.elapsedMs(),
    });
  };

  const clockNow = () => watchClockRef.current?.store.now() ?? 0;

  const clockPlay = (video: HTMLVideoElement) => {
    const binding = clockBindingRef.current;
    if (!binding) return;
    const sample = rememberVideoSample(video);
    binding.play(clockNow(), sample.mediaSec, sample.rate);
    syncLiveElapsedDisplay();
    reportClockState("playing", video);
  };

  const clockFreeze = (
    state: WatchPlaybackState,
    video?: HTMLVideoElement | null,
  ) => {
    const binding = clockBindingRef.current;
    if (!binding) return;
    const sample = rememberVideoSample(video);
    const now = clockNow();
    if (state === "paused") binding.pause(now, sample.mediaSec, sample.rate);
    else if (state === "buffering") binding.waiting(now, sample.mediaSec, sample.rate);
    else if (state === "error") binding.error(now, sample.mediaSec, sample.rate);
    else binding.ended(now, sample.mediaSec, sample.rate);
    syncLiveElapsedDisplay();
    reportClockState(state, video);
  };

  const clockSample = (video: HTMLVideoElement) => {
    const binding = clockBindingRef.current;
    if (!binding) return;
    const sample = rememberVideoSample(video);
    if (!video.paused && !video.ended && !video.seeking) {
      binding.sample(clockNow(), sample.mediaSec, sample.rate);
    }
    syncLiveElapsedDisplay();
  };

  // 每次媒体实例（url / reloadKey）绑定都生成新代次；旧实例迟到回调由时钟代次丢弃。
  useEffect(() => {
    const store = watchClockStore;
    const roomId = watchRoomId;
    if (!store || !roomId || vod) return;
    const previous = clockBindingRef.current;
    if (previous) {
      const previousSample = lastVideoSampleRef.current;
      previous.detach(store.now(), previousSample.mediaSec, previousSample.rate);
      if (clockBindingRef.current === previous) clockBindingRef.current = null;
    }
    const watch = watchClockRef.current;
    const clock = store.ensureOpen(roomId);
    const binding = clock.bindMedia();
    lastVideoSampleRef.current = { mediaSec: 0, rate: 1 };
    clockBindingRef.current = binding;
    const previousBind = lastBindRef.current;
    const pendingCause = pendingReloadCauseRef.current;
    pendingReloadCauseRef.current = null;
    let cause: WatchReloadCause;
    if (!previousBind) cause = watch?.reloadCause ?? "open";
    else if (previousBind.url !== url) cause = pendingCause ?? "source-change";
    else if (previousBind.reloadKey !== reloadKey) cause = pendingCause ?? "same-url-reload";
    else cause = pendingCause ?? watch?.reloadCause ?? "open";
    lastBindRef.current = { url, reloadKey };
    syncLiveElapsedDisplay(true);
    watch?.diagnostics?.recordBind({
      roomId,
      openGeneration: binding.openGeneration,
      mediaGeneration: binding.mediaGeneration,
      cause,
      state: "idle",
      mediaPosMs: lastVideoSampleRef.current.mediaSec * 1000,
      elapsedMs: clock.elapsedMs(),
    });
    return () => {
      const sample = lastVideoSampleRef.current;
      const elapsedBeforeDetach = binding.detach(store.now(), sample.mediaSec, sample.rate);
      if (clockBindingRef.current === binding) clockBindingRef.current = null;
      watch?.diagnostics?.recordClose({
        roomId,
        openGeneration: binding.openGeneration,
        mediaGeneration: binding.mediaGeneration,
        state: clock.getState(),
        mediaPosMs: sample.mediaSec * 1000,
        elapsedMs: elapsedBeforeDetach,
      });
    };
    // 只在媒体实例 key 变化时重建绑定；store/roomId 在页面生命周期内稳定。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [watchClockStore, watchRoomId, url, reloadKey, vod]);

  // 每 250ms 采样一次真实媒体进度并核对显示；后台节流/休眠返回时由可见性事件补采。
  useEffect(() => {
    const store = watchClockStore;
    const roomId = watchRoomId;
    if (!store || !roomId || vod) return;
    const sample = () => {
      const video = videoRef.current;
      if (video) {
        const binding = clockBindingRef.current;
        if (binding) {
          const info = rememberVideoSample(video);
          if (!video.paused && !video.ended && !video.seeking) {
            binding.sample(store.now(), info.mediaSec, info.rate);
          }
          syncLiveElapsedDisplay();
        }
      }
    };
    const timer = window.setInterval(sample, 250);
    const onVisibility = () => {
      if (typeof document === "undefined" || document.visibilityState !== "hidden") sample();
    };
    if (typeof document !== "undefined") document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener("focus", sample);
    sample();
    return () => {
      window.clearInterval(timer);
      if (typeof document !== "undefined") document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("focus", sample);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [watchClockStore, watchRoomId, vod]);

  // 换流（切画质/换房间/换窗口）时重置自救预算和进度显示。
  useEffect(() => {
    reloadsRef.current = 0;
    resumeAtSecRef.current = null;
    setScrubMs(null);
    setPositionMs(startMs + startAtRef.current * 1000);
  }, [url, startMs, startAtSec]);

  useEffect(() => () => clearPausedFrame(), [clearPausedFrame]);

  // 每个播放器实例独立持有自己的 hls 实例：这是「互不打架」的最小单元。
  useEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    clearPausedFrame();
    // 新 <video> 不继承旧元素的 volume；先解除上一个起播 promise 的占位，
    // 并递增起播代数使旧 play() 回调失效，让音量同步 effect 能把用户设置重新应用上去。
    playGenRef.current += 1;
    startingRef.current = false;
    const initialStartSec = computeInitialStartPosition(vod, startAtRef.current, resumeAtSecRef.current);
    resumeAtSecRef.current = null;
    seekFloorRef.current = vod ? initialStartSec : 0;
    initialSeekGuardRef.current = vod;
    programmaticSeekTargetRef.current = null;
    if (vod) {
      emitWatchUpdate(
        continuityRef.current!.beginPlayback({
          playbackId: playbackIdRef.current,
          durationMs: localMetaRef.current.durationMs,
          startTimelineMs: localMetaRef.current.startMs + initialStartSec * 1000,
          preserveCoverage: false,
          watchedPrefixMs,
        }),
      );
    }
    setMediaDuration(0);
    setPlaying(false);
    playingChangeRef.current?.(false);
    statsRef.current = EMPTY_STATS;
    setStats(EMPTY_STATS);
    lastQualityRef.current = null;
    statsChangeRef.current?.(null);
    nativeDecodeAttemptsRef.current = prepareNativeDecodeAttempt(
      nativeDecodeAttemptsRef.current,
      url,
      reloadKey,
    );

    const preferNativeLive = preferNativeLiveRef.current;
    const hlsJsSupported = Hls.isSupported();
    const nativeHlsSupported = Boolean(video.canPlayType("application/vnd.apple.mpegurl"));
    const basicMseFlv = !vod && livePlaybackModeRef.current === "light_flv"
      ? hasBasicMseFlvSupport()
      : false;
    const engine = chooseLivePlaybackEngine({
      vod,
      livePlaybackMode: livePlaybackModeRef.current,
      hlsJsSupported,
      preferNativeLive,
      nativeHlsSupported,
      mpegtsSupported: basicMseFlv,
      mpegtsLiveSupported: basicMseFlv,
      mpegtsH265Supported: true,
      codec: liveCodecRef.current,
    });
    if (engine === "light_capability_failed") {
      notifyPlaybackFeedback(false, sourceToken, "light_capability_failed");
      return;
    }

    if (engine === "mpegts") {
      if (mpegtsDecodeRecoveriesRef.current.url !== url) {
        mpegtsDecodeRecoveriesRef.current = { url, used: 0 };
      }
      mpegtsSuspendedRef.current = false;
      liveKbpsRef.current = 0;
      let destroyed = false;
      let stopped = false;
      let suspendedOnPause = false;
      let pausedSinceMs: number | null = video.paused ? Date.now() : null;
      let latencyState = createLiveFlvLatencyState();
      let bootTimeout: number | undefined;
      let wd = 0;
      let activeMpegts: MpegtsModule | null = null;
      let activePlayer: MpegtsPlayerInstance | null = null;
      let errorTeardownTimer: number | undefined;

      const cleanupTimers = () => {
        window.clearTimeout(bootTimeout);
        window.clearInterval(wd);
        window.clearTimeout(errorTeardownTimer);
        errorTeardownTimer = undefined;
      };
      const triggerFallbackOrRetry = (
        errorType: string,
        errorDetail: string,
        videoDecodeError: boolean,
      ) => {
        if (destroyed || stopped || sourceRef.current.token !== sourceToken) return;
        const action = mpegtsErrorAction({
          errorType,
          errorDetail,
          frameConfirmed: hasPresentableFirstFrame(video) || frameConfirmedRef.current,
          decodeRecoveriesUsed: mpegtsDecodeRecoveriesRef.current.used,
          videoDecodeError,
        });
        stopped = true;
        cleanupTimers();
        if (action === "retry") {
          mpegtsDecodeRecoveriesRef.current.used += 1;
          reportClockRecovery("watchdog-reload", video);
          pendingReloadCauseRef.current = "watchdog-reload";
          setReloadKey((value) => value + 1);
          return;
        }
        // mpegts.js 1.8.2 的 Transmuxer 以 Promise.resolve().then(() => _emitter.emit(...)) 转发事件；
        // 在 error 回调内同步销毁会使同轮微任务与下一 chunk 微任务读取 null.emit（实测 queueMicrotask 仍会在双 chunk 抛错）。
        // 延后到下一宏任务销毁，并保持 ERROR 监听直至清理，避免 events.emit('error') 抛错。
        errorTeardownTimer = window.setTimeout(() => {
          errorTeardownTimer = undefined;
          if (destroyed) return;
          destroyMpegtsPlayer(activePlayer);
          if (mpegtsRef.current === activePlayer) mpegtsRef.current = null;
          activePlayer = null;
        }, 0);
        notifyPlaybackFeedback(false, sourceToken, action);
      };
      const onStats = (info: { speed?: number }) => {
        if (Number.isFinite(info?.speed) && Number(info.speed) > 0) {
          liveKbpsRef.current = Math.round(Number(info.speed) * 8);
        }
      };
      const onMpegtsError = (errorType: string, errorDetail: string) => {
        triggerFallbackOrRetry(errorType, errorDetail, false);
      };
      const onFlvVideoError = () => {
        const isDecode = video.error?.code === NATIVE_MEDIA_ERR_DECODE;
        triggerFallbackOrRetry("MediaError", isDecode ? "MediaMSEError" : "videoError", isDecode);
      };
      const onPause = () => {
        if (pausedSinceMs === null) pausedSinceMs = Date.now();
      };
      const onPlay = () => {
        pausedSinceMs = null;
        clearPausedFrame();
        if (!destroyed && mpegtsSuspendedRef.current) {
          mpegtsSuspendedRef.current = false;
          if (onReloadRef.current) {
            reportClockRecovery("manual-retry");
            onReloadRef.current();
          } else {
            setReloadKey((value) => value + 1);
          }
          return;
        }
        // 记录短暂停恢复时的原始滞后基线，避免恢复瞬间直接跳帧破坏短暂停语义。
        if (video.buffered.length > 0) {
          const lastIdx = video.buffered.length - 1;
          latencyState = noteLiveFlvResumeLag(
            latencyState,
            video.buffered.end(lastIdx) - video.currentTime,
          );
        }
      };
      video.addEventListener("error", onFlvVideoError);
      video.addEventListener("pause", onPause);
      video.addEventListener("play", onPlay);

      void loadMpegts()
        .then((mpegts) => {
          if (destroyed || stopped || sourceRef.current.token !== sourceToken) return;
          const caps = probeMpegtsCapabilities(mpegts);
          if (
            !caps.supported ||
            !caps.liveSupported ||
            (isHevcCodecName(liveCodecRef.current) && !caps.h265Supported)
          ) {
            stopped = true;
            notifyPlaybackFeedback(false, sourceToken, "light_capability_failed");
            return;
          }
          activeMpegts = mpegts;
          let player: MpegtsPlayerInstance;
          try {
            player = createMpegtsLivePlayer(mpegts, url, video, {
              onStats,
              onError: onMpegtsError,
            });
          } catch {
            // create/attach/load 同步抛错时实例已在 helper 内清理；这里直接走有界回退，不抛到 ErrorBoundary。
            stopped = true;
            cleanupTimers();
            video.removeEventListener("error", onFlvVideoError);
            notifyPlaybackFeedback(false, sourceToken, "light_first_frame_failed");
            return;
          }
          // 若 load() 内同步触发了 ERROR 回调，保留已排队的宏任务销毁/重试并退出，不启动定时器。
          activePlayer = player;
          if (destroyed || stopped || sourceRef.current.token !== sourceToken) {
            if (!stopped) {
              try {
                player.off(mpegts.Events.STATISTICS_INFO, onStats);
                player.off(mpegts.Events.ERROR, onMpegtsError);
              } catch {
                // 忽略已销毁实例的解绑异常。
              }
              destroyMpegtsPlayer(player);
              if (mpegtsRef.current === player) mpegtsRef.current = null;
              activePlayer = null;
            }
            return;
          }
          mpegtsRef.current = player;
          bootTimeout = window.setTimeout(() => {
            if (destroyed || stopped || sourceRef.current.token !== sourceToken) return;
            if (!hasPresentableFirstFrame(video) && !frameConfirmedRef.current) {
              stopped = true;
              cleanupTimers();
              destroyMpegtsPlayer(player);
              if (mpegtsRef.current === player) mpegtsRef.current = null;
              activePlayer = null;
              notifyPlaybackFeedback(false, sourceToken, "light_first_frame_failed");
            }
          }, MANIFEST_BOOT_TIMEOUT_MS);
          startPlayback(video);

          let flvWatchdog: PlaybackWatchdogState = { lastTime: -1, stalls: 0, stableTicks: 0 };
          wd = window.setInterval(() => {
            if (destroyed || stopped) return;
            const confirmed = hasPresentableFirstFrame(video) || frameConfirmedRef.current;
            if (confirmed) window.clearTimeout(bootTimeout);
            // mpegts.js 在直播下忽略 lazyLoad 且不清理前向缓冲：长暂停或前向缓冲达上限时完整销毁播放器，
            // 避免 unload() 后异步 SourceBuffer updateend 触发空引用异常，并释放前向缓冲与本机连接。
            if (video.paused && !mpegtsSuspendedRef.current) {
              const now = Date.now();
              if (pausedSinceMs === null) pausedSinceMs = now;
              const forwardBufferedSec =
                video.buffered.length > 0
                  ? Math.max(0, video.buffered.end(video.buffered.length - 1) - video.currentTime)
                  : 0;
              if (
                shouldSuspendLiveFlvPause({
                  paused: true,
                  pausedMs: now - pausedSinceMs,
                  forwardBufferedSec,
                })
              ) {
                suspendedOnPause = true;
                mpegtsSuspendedRef.current = true;
                stopped = true;
                liveKbpsRef.current = 0;
                cleanupTimers();
                // 释放 mpegts.js 前同步保存有界末帧（仅 <video> 本身，不含控件/弹幕，失败则优雅降级）。
                if (capturePausedVideoFrameInto(video, pausedFrameCanvasRef.current)) {
                  pausedFrameActiveRef.current = true;
                  setHasPausedFrame(true);
                }
                try {
                  player.off(mpegts.Events.STATISTICS_INFO, onStats);
                  player.off(mpegts.Events.ERROR, onMpegtsError);
                } catch {
                  // 忽略解绑异常。
                }
                video.removeEventListener("error", onFlvVideoError);
                destroyMpegtsPlayer(player);
                if (mpegtsRef.current === player) mpegtsRef.current = null;
                activePlayer = null;
                return;
              }
            }
            if (!video.paused && video.buffered.length > 0) {
              const lastIdx = video.buffered.length - 1;
              const catchUp = stepLiveFlvLatencyCatchUp(latencyState, {
                nowMs: Date.now(),
                frameConfirmed: confirmed,
                paused: video.paused,
                seeking: video.seeking,
                starting: startingRef.current,
                readyState: video.readyState,
                currentTime: video.currentTime,
                bufferedStart: video.buffered.start(lastIdx),
                bufferedEnd: video.buffered.end(lastIdx),
              });
              latencyState = catchUp.state;
              if (catchUp.seekTo !== null) {
                try {
                  video.currentTime = catchUp.seekTo;
                } catch {
                  // 缓冲区刚切换时忽略定位异常，留待后续轮询再判定。
                }
                return;
              }
            }
            const step = stepPlaybackWatchdog(flvWatchdog, {
              manifestReady: confirmed,
              readyState: video.readyState,
              paused: video.paused,
              seeking: video.seeking,
              currentTime: video.currentTime,
              starting: startingRef.current,
              startPaused: startPausedRef.current,
            });
            flvWatchdog = step.state;
            if (step.healthy) reloadsRef.current = 0;
            if (step.action === "reload") {
              if (reloadsRef.current < 1) {
                reloadsRef.current += 1;
                stopped = true;
                cleanupTimers();
                pendingReloadCauseRef.current = "watchdog-reload";
                reportClockRecovery("watchdog-reload", video);
                setReloadKey((value) => value + 1);
              } else {
                stopped = true;
                cleanupTimers();
                destroyMpegtsPlayer(player);
                if (mpegtsRef.current === player) mpegtsRef.current = null;
                activePlayer = null;
                notifyPlaybackFeedback(false, sourceToken, "light_stream_error");
              }
            }
          }, 2000);
        })
        .catch(() => {
          if (destroyed || stopped || sourceRef.current.token !== sourceToken) return;
          stopped = true;
          video.removeEventListener("error", onFlvVideoError);
          notifyPlaybackFeedback(false, sourceToken, "light_capability_failed");
        });

      return () => {
        destroyed = true;
        clearPausedFrame();
        if (suspendedOnPause) mpegtsSuspendedRef.current = false;
        playGenRef.current += 1;
        liveKbpsRef.current = 0;
        cleanupTimers();
        if (activePlayer && activeMpegts) {
          try {
            activePlayer.off(activeMpegts.Events.STATISTICS_INFO, onStats);
            activePlayer.off(activeMpegts.Events.ERROR, onMpegtsError);
          } catch {
            // 忽略已销毁实例的解绑异常。
          }
        }
        video.removeEventListener("error", onFlvVideoError);
        video.removeEventListener("pause", onPause);
        video.removeEventListener("play", onPlay);
        destroyMpegtsPlayer(activePlayer);
        if (mpegtsRef.current === activePlayer) mpegtsRef.current = null;
        activePlayer = null;
        video.removeAttribute("src");
        video.load();
      };
    }

    if (engine === "hls") {
      const hls = new Hls({
        // 我们产出的不是 LL-HLS（没有 EXT-X-PART），开低延迟模式只会让 hls.js
        // 一直去蹭直播边缘，切画质后容易卡在分片边界上。
        lowLatencyMode: false,
        backBufferLength: 30,
        liveSyncDurationCount: 3,
        maxBufferLength: 12,
        // 点播显式给非负秒数（含 0），避免渐进 EVENT 清单无 ENDLIST 时 -1 跳去直播边缘；直播保持 -1。
        startPosition: initialStartSec,
      });
      let recoveryState = createMediaRecoveryState();
      let recoveryCycleTimer: number | undefined;
      let networkRecoveries = 0;
      let manifestRetries = 0;
      let manifestLoaded = false;
      let destroyed = false;
      let fatalFired = false;
      let retryTimer: number | undefined;
      let bootTimeout: number | undefined;
      let wd = 0;
      const replayStart = initialStartSec > 0
        ? prepareReplayStart(
            video,
            initialStartSec,
            startPausedRef.current,
            () => !destroyed && !fatalFired && sourceRef.current.token === sourceToken &&
              video === videoRef.current,
            () => startPlayback(video, false),
          )
        : null;
      replayStartRef.current = replayStart;
      const clearRecoveryCycleTimer = () => {
        if (recoveryCycleTimer !== undefined) {
          window.clearTimeout(recoveryCycleTimer);
          recoveryCycleTimer = undefined;
        }
      };
      const reportFatal = (detail: string) => {
        if (destroyed || fatalFired || sourceRef.current.token !== sourceToken) return;
        fatalFired = true;
        replayStart?.cancel();
        if (replayStart) setPlaying(false);
        clearRecoveryCycleTimer();
        window.clearInterval(wd);
        window.clearTimeout(retryTimer);
        window.clearTimeout(bootTimeout);
        // 致命错误后停止继续无效拉分片，避免后台请求风暴。
        try {
          hls.stopLoad();
        } catch {
          // 已销毁的实例无需再停流。
        }
        if (localMetaRef.current.vod) {
          emitWatchUpdate(continuityRef.current!.interrupt());
        }
        const lightReason = hlsLightFallbackReason({
          vod: localMetaRef.current.vod,
          livePlaybackMode: livePlaybackModeRef.current,
          frameConfirmed: frameConfirmedRef.current,
          isDecodeFailure: false,
          details: detail,
        });
        if (lightReason) {
          notifyPlaybackFeedback(false, sourceToken, lightReason);
          return;
        }
        fatalRef.current?.(detail);
      };
      const reportDecodeFailure = (detail: string) => {
        if (destroyed || fatalFired) return;
        const lightReason = hlsLightFallbackReason({
          vod: localMetaRef.current.vod,
          livePlaybackMode: livePlaybackModeRef.current,
          frameConfirmed: frameConfirmedRef.current,
          isDecodeFailure: true,
          details: detail,
        });
        if (lightReason) {
          fatalFired = true;
          clearRecoveryCycleTimer();
          window.clearInterval(wd);
          window.clearTimeout(retryTimer);
          window.clearTimeout(bootTimeout);
          try {
            hls.stopLoad();
          } catch {
            // 已销毁实例无需停流。
          }
          notifyPlaybackFeedback(false, sourceToken, lightReason);
          return;
        }
        notifyPlaybackFeedback(false, sourceToken);
        reportFatal(detail);
      };
      const handleMediaFailure = (details: string | null, fromVideoError = false) => {
        if (destroyed || fatalFired || sourceRef.current.token !== sourceToken) return;
        const videoDecodeError =
          fromVideoError || video.error?.code === NATIVE_MEDIA_ERR_DECODE;
        const step = observeMediaRecoveryFailure(recoveryState, {
          source: fromVideoError ? "video" : "hls",
          details,
          videoDecodeError,
          codecUnsupported: codecUnsupportedRef.current,
        });
        recoveryState = step.state;
        if (step.action === "paired") return;
        if (step.action === "decode-failed") {
          clearRecoveryCycleTimer();
          reportDecodeFailure(
            details ?? (videoDecodeError ? "mediaError:3" : "videoDecodeError"),
          );
          return;
        }
        if (step.action === "fatal") {
          clearRecoveryCycleTimer();
          reportFatal(details ?? "videoError");
          return;
        }
        // 新的媒体恢复周期：配对窗口只在同一失败内合并 HLS 与 video.error。
        clearRecoveryCycleTimer();
        recoveryCycleTimer = window.setTimeout(() => {
          recoveryCycleTimer = undefined;
          recoveryState = clearMediaRecoveryCycle(recoveryState);
        }, MEDIA_RECOVERY_DEDUPE_MS);
        reportClockRecovery("hls-media-recovery", video);
        replayStart?.resetMedia();
        hls.recoverMediaError();
      };
      const onHlsVideoError = () => {
        if (video.error?.code !== NATIVE_MEDIA_ERR_DECODE) return;
        handleMediaFailure(null, true);
      };
      const closeRecoveryCycle = () => {
        clearRecoveryCycleTimer();
        recoveryState = clearMediaRecoveryCycle(recoveryState);
      };
      const onHlsMediaRecovered = () => {
        clearRecoveryCycleTimer();
        recoveryState = createMediaRecoveryState();
        replayStart?.onBuffered();
      };
      hlsRef.current = hls;
      video.addEventListener("error", onHlsVideoError);
      hls.on(Hls.Events.MEDIA_ATTACHED, closeRecoveryCycle);
      hls.on(Hls.Events.FRAG_BUFFERED, onHlsMediaRecovered);
      if (replayStart) hls.on(Hls.Events.LEVEL_UPDATED, replayStart.tryStart);
      hls.attachMedia(video);
      hls.loadSource(url);
      bootTimeout = window.setTimeout(() => {
        if (!manifestLoaded) reportFatal("manifestLoadTimeOut");
      }, MANIFEST_BOOT_TIMEOUT_MS);
      hls.on(Hls.Events.MANIFEST_PARSED, () => {
        if (destroyed || fatalFired || sourceRef.current.token !== sourceToken) return;
        manifestLoaded = true;
        manifestRetries = 0;
        window.clearTimeout(bootTimeout);
        window.clearTimeout(retryTimer);
        if (!replayStart) startPlayback(video);
        else if (replayStart.pendingTarget !== null) setPlaying(!replayStart.paused);
      });
      hls.on(Hls.Events.ERROR, (_event, data) => {
        if (!data.fatal || destroyed || fatalFired || sourceRef.current.token !== sourceToken) return;
        if (data.type === Hls.ErrorTypes.MEDIA_ERROR) {
          handleMediaFailure(data.details ?? null);
          return;
        }
        if (data.type === Hls.ErrorTypes.NETWORK_ERROR) {
          // 首个清单尚未加载成功时 hls.startLoad() 是空操作，必须退避重调 loadSource(url)。
          if (isManifestStageError(manifestLoaded, data.details)) {
            manifestRetries += 1;
            const delay = manifestRetryDelayMs(manifestRetries);
            if (delay !== null) {
              window.clearTimeout(retryTimer);
              retryTimer = window.setTimeout(() => {
                if (!destroyed && !fatalFired) {
                  reportClockRecovery("manifest-retry", video);
                  hls.loadSource(url);
                }
              }, delay);
              return;
            }
            reportFatal(data.details);
            return;
          }
          if (hlsNetworkErrorAction(networkRecoveries) === "retry") {
            networkRecoveries += 1;
            reportClockRecovery("hls-network-recovery", video);
            hls.startLoad(replayStart?.pendingTarget ?? -1);
            return;
          }
          reportFatal(data.details);
          return;
        }
        reportFatal(data.details);
      });
      // 卡死看门狗：直播流偶尔会停在分片边界，进度不动就拉回直播边缘，连续卡就报错让用户重试；
      // 清单解析成功后首片长期 readyState < 2 也算卡死，不能等到 play 成功后才启动检查。
      let watchdog: PlaybackWatchdogState = { lastTime: -1, stalls: 0, stableTicks: 0 };
      wd = window.setInterval(() => {
        if (destroyed || fatalFired) return;
        replayStart?.tryStart();
        const pendingTarget = replayStart?.pendingTarget;
        const step = stepPlaybackWatchdog(watchdog, {
          manifestReady: manifestLoaded,
          readyState: video.readyState,
          paused: video.paused,
          seeking: video.seeking,
          currentTime: video.currentTime,
          starting: startingRef.current,
          waitingForPosition: pendingTarget != null,
          startPaused: startPausedRef.current,
        });
        watchdog = step.state;
        if (step.healthy) {
          clearRecoveryCycleTimer();
          recoveryState = createMediaRecoveryState();
          networkRecoveries = 0;
          reloadsRef.current = 0;
        }
        if (step.action === "nudge") {
          hls.startLoad(pendingTarget ?? -1);
          if (!step.awaitingFirstFrame) {
            // 点播没有「直播边缘」可回，卡住只能重载分片。
            const live = vod ? null : hls.liveSyncPosition;
            if (live !== null && Math.abs(live - video.currentTime) > 2) video.currentTime = live;
          }
        } else if (step.action === "reload") {
          if (reloadsRef.current < 2 && !(pendingTarget != null && replayStart?.paused)) {
            reloadsRef.current += 1;
            const position = pendingTarget ?? video.currentTime;
            if (vod && Number.isFinite(position) && (position > 0 || pendingTarget === 0)) {
              resumeAtSecRef.current = position;
            }
            window.clearInterval(wd);
            pendingReloadCauseRef.current = "watchdog-reload";
            reportClockRecovery("watchdog-reload", video);
            setReloadKey((value) => value + 1);
          } else {
            reportFatal("stalled");
          }
        }
      }, 2000);
      return () => {
        destroyed = true;
        replayStart?.cancel();
        replayStartRef.current = null;
        playGenRef.current += 1;
        clearRecoveryCycleTimer();
        window.clearInterval(wd);
        window.clearTimeout(retryTimer);
        window.clearTimeout(bootTimeout);
        video.removeEventListener("error", onHlsVideoError);
        hls.destroy();
        hlsRef.current = null;
      };
    }

    // Safari 走原生 HLS。首个分片就绪时 seekable 可能只到 2s，必须等
    // 目标位置进入 seekable 再 seek 起播；否则 currentTime 被夹回窗口头，
    // seekFloorRef 会把进度条和弹幕冻结几十秒。
    let destroyed = false;
    let fatalFired = false;
    let metadataLoaded = false;
    let recoveryScheduled = false;
    let wd = 0;
    const nativeStart = initialStartSec > 0
      ? prepareNativeReplayStart(
          video,
          initialStartSec,
          startPausedRef.current,
          () => !destroyed && !fatalFired && !recoveryScheduled &&
            sourceRef.current.token === sourceToken && video === videoRef.current,
          () => startPlayback(video, false),
        )
      : null;
    replayStartRef.current = nativeStart;
    const reportFatal = (detail: string) => {
      if (destroyed || fatalFired || sourceRef.current.token !== sourceToken) return;
      fatalFired = true;
      window.clearInterval(wd);
      window.clearTimeout(bootTimeout);
      if (nativeStart) {
        nativeStart.cancel();
        window.clearTimeout(clickTimer.current);
        setPlaying(false);
      }
      try {
        hlsRef.current?.stopLoad();
      } catch {
        // 无 HLS 实例时无需停流。
      }
      if (localMetaRef.current.vod) {
        emitWatchUpdate(continuityRef.current!.interrupt());
      }
      const lightReason = hlsLightFallbackReason({
        vod: localMetaRef.current.vod,
        livePlaybackMode: livePlaybackModeRef.current,
        frameConfirmed: frameConfirmedRef.current,
        isDecodeFailure: false,
        details: detail,
      });
      if (lightReason) {
        notifyPlaybackFeedback(false, sourceToken, lightReason);
        return;
      }
      fatalRef.current?.(detail);
    };
    const reportDecodeFailure = (detail: string) => {
      if (destroyed || fatalFired) return;
      const lightReason = hlsLightFallbackReason({
        vod: localMetaRef.current.vod,
        livePlaybackMode: livePlaybackModeRef.current,
        frameConfirmed: frameConfirmedRef.current,
        isDecodeFailure: true,
        details: detail,
      });
      if (lightReason) {
        fatalFired = true;
        window.clearInterval(wd);
        window.clearTimeout(bootTimeout);
        notifyPlaybackFeedback(false, sourceToken, lightReason);
        return;
      }
      notifyPlaybackFeedback(false, sourceToken);
      reportFatal(detail);
    };
    const bootTimeout = window.setTimeout(() => {
      if (!metadataLoaded) reportFatal("manifestLoadTimeOut");
    }, MANIFEST_BOOT_TIMEOUT_MS);
    const onNativeError = () => {
      if (destroyed || fatalFired || sourceRef.current.token !== sourceToken) return;
      const code = video.error?.code ?? null;
      const attemptsUsed =
        nativeDecodeAttemptsRef.current.url === url ? nativeDecodeAttemptsRef.current.attempts : 0;
      const action = nativeMediaErrorAction(code, attemptsUsed);
      if (action === "retry") {
        if (recoveryScheduled) return;
        recoveryScheduled = true;
        const resumeAt = nativeRetryResumeSec(vod, video.currentTime);
        if (resumeAt !== null) resumeAtSecRef.current = resumeAt;
        nativeDecodeAttemptsRef.current = scheduleNativeDecodeRetry(
          url,
          reloadKey,
          attemptsUsed,
        );
        reportClockRecovery("watchdog-reload", video);
        pendingReloadCauseRef.current = "watchdog-reload";
        setReloadKey((value) => value + 1);
        return;
      }
      if (action === "decode-failed") {
        reportDecodeFailure(code ? `mediaError:${code}` : "mediaError");
        return;
      }
      reportFatal(code ? `mediaError:${code}` : "mediaError");
    };
    const onLoaded = () => {
      if (destroyed || fatalFired || recoveryScheduled || sourceRef.current.token !== sourceToken) return;
      metadataLoaded = true;
      window.clearTimeout(bootTimeout);
      if (nativeStart) nativeStart.waitForSeekable(window, () => reportFatal("stalled"));
      else startPlayback(video);
    };
    let nativeWatchdog: PlaybackWatchdogState = { lastTime: -1, stalls: 0, stableTicks: 0 };
    wd = window.setInterval(() => {
      if (destroyed || fatalFired) return;
      const step = stepPlaybackWatchdog(nativeWatchdog, {
        manifestReady: metadataLoaded,
        readyState: video.readyState,
        paused: video.paused,
        seeking: video.seeking,
        currentTime: video.currentTime,
        starting: startingRef.current,
        startPaused: startPausedRef.current,
      });
      nativeWatchdog = step.state;
      if (step.healthy) reloadsRef.current = 0;
      if (step.action === "reload") {
        if (reloadsRef.current < 2) {
          reloadsRef.current += 1;
          if (vod && Number.isFinite(video.currentTime) && video.currentTime > 0) {
            resumeAtSecRef.current = video.currentTime;
          }
          window.clearInterval(wd);
          pendingReloadCauseRef.current = "watchdog-reload";
          reportClockRecovery("watchdog-reload", video);
          setReloadKey((value) => value + 1);
        } else {
          reportFatal("stalled");
        }
      }
    }, 2000);
    video.addEventListener("loadedmetadata", onLoaded, { once: true });
    video.addEventListener("error", onNativeError);
    video.src = url;
    return () => {
      destroyed = true;
      playGenRef.current += 1;
      window.clearInterval(wd);
      window.clearTimeout(bootTimeout);
      nativeStart?.cancel();
      replayStartRef.current = null;
      video.removeEventListener("loadedmetadata", onLoaded);
      video.removeEventListener("error", onNativeError);
      video.removeAttribute("src");
      video.load();
    };
  }, [url, reloadKey, vod, sourceToken, livePlaybackMode, notifyPlaybackFeedback, clearPausedFrame]);

  // 同窗复用：后端可能返回同一个 url、只更新 offsetMs。此时 hls 不会重建，
  // 必须由 startAtSec 变化把 local currentTime 拉到新位置。
  // 仅在 url 未变时触发，避免新 url 首次起播时与 hls.js / Safari onLoaded 竞态。
  const lastStartUrlRef = useRef<string | undefined>(undefined);
  const lastSeekTargetRef = useRef<{ url: string; startAtSec?: number; seekRevision?: number } | null>(null);
  const localSeekTargetRef = useRef<number | null>(null);
  const skipRevisionSeekRef = useRef(false);
  useEffect(() => {
    const sameUrl = lastStartUrlRef.current === url;
    lastStartUrlRef.current = url;
    const previousTarget = lastSeekTargetRef.current;
    const sameTarget = previousTarget?.url === url && previousTarget.startAtSec === startAtSec;
    lastSeekTargetRef.current = { url, startAtSec, seekRevision };
    // StrictMode 首挂会重复执行 effect，不是用户发起的同窗定位。
    if (sameTarget && previousTarget.seekRevision === seekRevision) return;
    if (!sameTarget) localSeekTargetRef.current = null;
    // 窗内拖动/快进退会触发 onSeeked 并顺带推进 seekRevision；那次定位已经由本地完成，
    // 不能因为同值 startAtSec 又把视频拉回窗口起点。
    const skipRevisionOnly = sameUrl && sameTarget && skipRevisionSeekRef.current;
    skipRevisionSeekRef.current = false;
    if (skipRevisionOnly) return;
    const video = videoRef.current;
    if (!sameUrl || !video || !vod || startAtSec === undefined || startAtSec < 0) return;
    replayStartRef.current?.cancel();
    const target = startAtSec;
    initialSeekGuardRef.current = false;
    emitWatchUpdate(
      continuityRef.current!.beginPlayback({
        playbackId: playbackIdRef.current,
        durationMs: localMetaRef.current.durationMs,
        startTimelineMs: localMetaRef.current.startMs + target * 1000,
        preserveCoverage: true,
      }),
    );
    if (Math.abs(video.currentTime - target) < 0.5) {
      if (!video.paused && !video.seeking && !video.ended) {
        emitWatchUpdate(continuityRef.current!.play(localMetaRef.current.startMs + video.currentTime * 1000));
      }
      if (!startPausedRef.current && video.paused) startPlayback(video);
      return;
    }
    let cancelled = false;
    let applied = false;
    let timer = 0;
    let stop = 0;
    const cleanup = () => {
      cancelled = true;
      window.clearInterval(timer);
      window.clearTimeout(stop);
    };
    const apply = () => {
      if (cancelled) return;
      if (Math.abs(video.currentTime - target) < 0.5) {
        applied = true;
        cleanup();
        return;
      }
      if (!containsSeekTarget(video.seekable, target)) return;
      try {
        programmaticSeekTargetRef.current = target;
        video.currentTime = target;
        seekFloorRef.current = target;
        applied = true;
      } catch {
        programmaticSeekTargetRef.current = null;
        return;
      }
      cleanup();
      if (!startPausedRef.current && video.paused) startPlayback(video);
    };
    apply();
    if (!cancelled) {
      timer = window.setInterval(apply, 150);
      stop = window.setTimeout(() => {
        cleanup();
        if (!applied) seekFloorRef.current = video.currentTime;
      }, 8_000);
    }
    return cleanup;
  }, [startAtSec, seekRevision, vod, url]);

  // 统计信息每秒刷新一次，不参与 React 的高频路径。
  useEffect(() => {
    const timer = window.setInterval(() => {
      const video = videoRef.current;
      if (!video) return;
      const quality = readVideoPlaybackQuality(video);
      const level = hlsRef.current?.levels[hlsRef.current.currentLevel];
      const dropped = quality.droppedVideoFrames;
      const total = quality.totalVideoFrames;
      const at = performance.now();
      const prev = lastQualityRef.current;
      let dropRate = 0;
      let dropRatio = 0;
      // 换源或重新加载后计数器会归零，此时只重建基线，不产生负增量。
      if (prev && dropped >= prev.dropped && total >= prev.total) {
        const seconds = Math.max(0.001, (at - prev.at) / 1000);
        const droppedDelta = dropped - prev.dropped;
        const totalDelta = total - prev.total;
        dropRate = droppedDelta / seconds;
        dropRatio = totalDelta > 0 ? (droppedDelta / totalDelta) * 100 : 0;
      }
      lastQualityRef.current = { dropped, total, at };
      const next: PlayerStats = {
        width: video.videoWidth,
        height: video.videoHeight,
        kbps: mpegtsRef.current ? liveKbpsRef.current : Math.round((level?.bitrate ?? 0) / 1000),
        kbpsKind: mpegtsRef.current ? "throughput" : "bitrate",
        dropped,
        dropRate,
        dropRatio,
      };
      statsRef.current = next;
      setStats(next);
      statsChangeRef.current?.(next);
    }, 1000);
    return () => window.clearInterval(timer);
  }, []);

  // 元数据/首帧/播放/尺寸变化时立刻同步，不等每秒统计轮询。
  useEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    const events = ["loadedmetadata", "loadeddata", "playing", "resize"] as const;
    const onEvent = () => syncVideoDimensions();
    for (const name of events) video.addEventListener(name, onEvent);
    return () => {
      for (const name of events) video.removeEventListener(name, onEvent);
    };
  }, [url, reloadKey, syncVideoDimensions]);

  // 首帧确认：必须已有可呈现帧和解码尺寸，loadedmetadata 不算；只认当前媒体源。
  useEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    let confirmed = false;
    const events = ["loadeddata", "canplay", "playing", "resize"] as const;
    const checkFirstFrame = () => {
      if (confirmed || sourceRef.current.token !== sourceToken) return;
      if (!hasPresentableFirstFrame(video)) return;
      confirmed = true;
      confirmPresentedFrame(video, sourceToken);
    };
    for (const name of events) video.addEventListener(name, checkFirstFrame);
    return () => {
      for (const name of events) video.removeEventListener(name, checkFirstFrame);
    };
  }, [sourceToken, confirmPresentedFrame]);

  useEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    video.volume = volume;
    // 起播静音是自动播放策略的临时状态，promise 成功后由 startPlayback
    // 恢复；此处在起播阶段只同步 volume，不抢先把 muted 打开。
    if (!startingRef.current) video.muted = volume === 0;
  }, [volume, url, reloadKey]);

  // 新片段/新窗口/换源后的 <video> 会回到默认倍速；沿用外层持有的倍速偏好。
  useEffect(() => {
    const video = videoRef.current;
    if (!video || !Number.isFinite(playbackRate) || playbackRate <= 0) return;
    if (Math.abs(video.playbackRate - playbackRate) <= 1e-6) return;
    try {
      video.playbackRate = playbackRate;
    } catch {
      // 浏览器拒绝的倍速保持原值，下一次 ratechange 会回传实际倍速。
    }
  }, [playbackRate, url, reloadKey]);

  const withinWindow = (targetMs: number) => {
    const video = videoRef.current;
    if (!video || targetMs > windowEndMs || (targetMs === windowEndMs && windowEndMs !== durationMs)) return false;
    const local = (targetMs - startMs) / 1000;
    const total = Number.isFinite(video.duration) ? video.duration : 0;
    return local >= 0 && (total <= 0 || local <= total);
  };

  const scrub = (targetMs: number) => {
    setScrubMs(targetMs);
    const video = videoRef.current;
    // 窗口内的位置直接就地拖动，不用惊动后端。
    if (video && withinWindow(targetMs)) seekWithinWindow(video, targetMs);
  };

  const seekWithinWindow = (video: HTMLVideoElement, targetMs: number) => {
    seekFloorRef.current = Math.max(0, (targetMs - startMs) / 1000);
    replayStartRef.current?.seekTo(seekFloorRef.current);
    localSeekTargetRef.current = seekFloorRef.current;
    video.currentTime = seekFloorRef.current;
  };

  // 等待非零起播定位时元素仍是 paused，窗口跳转应沿用用户的播放意图。
  const replayPaused = () => {
    const startup = replayStartRef.current;
    return startup?.pendingTarget != null ? startup.paused : videoRef.current?.paused ?? !playing;
  };

  useImperativeHandle(replayControls, () => ({
    paused: replayPaused,
    variantStart: (positionMs) => replayVariantStart(
      positionMs,
      replayPaused(),
      videoRef.current?.ended === true,
      windowEndMs,
      durationMs ?? 0,
    ),
    seekLocal(targetMs) {
      const video = videoRef.current;
      if (!vod || !video || video.readyState < 1 || !withinWindow(targetMs)) return false;
      scrubbingRef.current = false;
      setScrubMs(null);
      seekWithinWindow(video, targetMs);
      setPositionMs(targetMs);
      onPositionChange?.(targetMs);
      return true;
    },
  }));

  const commitScrub = () => {
    scrubbingRef.current = false;
    const target = scrubMs;
    setScrubMs(null);
    if (target !== null) onManualSeek?.();
    if (target !== null && onSeek && !withinWindow(target)) {
      onSeek(target, { startPaused: replayPaused() });
    }
  };

  const toggle = () => {
    const video = videoRef.current;
    if (!video) return;
    const startup = replayStartRef.current;
    if (startup && "waitForSeekable" in startup) window.clearTimeout(clickTimer.current);
    if (startup?.pendingTarget != null) {
      startup.togglePause();
      setPlaying(!startup.paused);
      return;
    }
    startup?.cancel();
    if (video.paused) {
      // 长暂停后已销毁 mpegts.js 实例释放缓冲与连接：先清除末帧再重连直播边缘，避免恢复旧帧滞留。
      if (!vod && mpegtsSuspendedRef.current) {
        clearPausedFrame();
        mpegtsSuspendedRef.current = false;
        if (onReloadRef.current) {
          reportClockRecovery("manual-retry");
          onReloadRef.current();
        } else {
          setReloadKey((value) => value + 1);
        }
        return;
      }
      // 直播 MSE 自动清理了旧缓冲时，恢复播放先贴近可播边缘避免卡在已回收位置。
      if (!vod && mpegtsRef.current && video.buffered.length > 0) {
        const start = video.buffered.start(0);
        const end = video.buffered.end(video.buffered.length - 1);
        if (video.currentTime < start && end > start) {
          try {
            video.currentTime = Math.max(start, end - 0.5);
          } catch {
            // 缓冲区刚切换时忽略定位异常，交给播放时钟自然前进。
          }
        }
      }
      void video.play().catch(() => setPlaying(false));
    } else video.pause();
  };

  const dismissOverlays = () => {
    setPrefsOpen(false);
    setQualityOpen(false);
  };

  // 直播双击只切全屏。第二次 click 先于 dblclick 到达，不能让第一次点击抢先暂停。
  const clickTimer = useRef<number | undefined>(undefined);
  const dismissedOnClick = useRef(false);
  useEffect(() => () => window.clearTimeout(clickTimer.current), [url, reloadKey]);
  const handleStageClick = (event: React.MouseEvent) => {
    window.clearTimeout(clickTimer.current);
    if (workspaceFullscreen && event.detail > 1) return;
    dismissedOnClick.current = false;
    if (!qualityOpen && !prefsOpen && columnChat?.messages?.reading) {
      dismissedOnClick.current = true;
      columnChat.messages.onRead(null);
      return;
    }
    if (resolveStageClickAction({ prefsOpen, qualityOpen }) === "dismiss-overlays") {
      dismissedOnClick.current = true;
      dismissOverlays();
      return;
    }
    if (!workspaceFullscreen) return toggle();
    const startup = replayStartRef.current;
    if (startup?.pendingTarget != null && "waitForSeekable" in startup) {
      // 单击延迟期间可能刚好完成自动续播。以点击时显示的按钮为准，避免再次反转。
      clickTimer.current = window.setTimeout(() => {
        if (startup !== replayStartRef.current) return;
        if (startup.pendingTarget != null || videoRef.current?.paused === !playing) toggle();
      }, 300);
    } else {
      clickTimer.current = window.setTimeout(toggle, 300);
    }
  };

  const toggleMute = () => {
    onVolumeChange(volume > 0 ? 0 : 0.8);
  };

  const fullscreen = () => {
    if (workspaceFullscreen) {
      workspaceFullscreen.toggle();
      return;
    }
    const shell = shellRef.current;
    if (!shell) return;
    const request = documentFullscreenElement()
      ? exitDocumentFullscreen()
      : requestDocumentFullscreen(shell);
    void request.catch(() => undefined);
  };

  // 剧院模式的键盘跳转：窗口内直接改 currentTime，窗口外交给外层重开。
  const seekBy = (deltaMs: number) => {
    if (!vod || !onSeek) return;
    onManualSeek?.();
    const base = scrubMs ?? positionMs;
    const target = Math.min(Math.max(0, base + deltaMs), durationMs ?? 0);
    setScrubMs(null);
    const video = videoRef.current;
    if (video && withinWindow(target)) {
      seekWithinWindow(video, target);
      setPositionMs(target);
      onPositionChange?.(target);
    } else {
      onSeek(target, { startPaused: replayPaused() });
    }
  };

  useEffect(() => {
    if (!hotkeys) return;
    const onKeyDown = (event: globalThis.KeyboardEvent) => {
      const ownerDialog = shellRef.current?.closest('[role="dialog"]') ?? null;
      if (shouldIgnorePlayerHotkey(event, ownerDialog)) return;
      // 键盘操作也算一次交互：把控制条亮出来，否则空格暂停后用户看不到反馈。
      wakeChrome();
      switch (event.key) {
        case " ":
          event.preventDefault();
          toggle();
          break;
        case "ArrowLeft":
        case "ArrowRight":
          if (!vod) return;
          event.preventDefault();
          seekBy(event.key === "ArrowLeft" ? -10_000 : 10_000);
          break;
        case "f":
        case "F":
          event.preventDefault();
          fullscreen();
          break;
        case "m":
        case "M":
          event.preventDefault();
          toggleMute();
          break;
        case "d":
        case "D":
          if (!onToggleDanmaku) return;
          event.preventDefault();
          onToggleDanmaku();
          break;
        default:
          break;
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [hotkeys, vod, positionMs, scrubMs, startMs, windowMs, mediaDuration, durationMs, onSeek, onManualSeek, onPositionChange, onToggleDanmaku, volume]);

  const muted = volume === 0;
  const pipSupported =
    typeof document !== "undefined" &&
    document.pictureInPictureEnabled === true &&
    typeof document.exitPictureInPicture === "function" &&
    typeof HTMLVideoElement !== "undefined" &&
    typeof HTMLVideoElement.prototype.requestPictureInPicture === "function";

  useEffect(() => {
    if (hasWatchClock || vod) return;
    setFallbackElapsed(0);
    const timer = window.setInterval(() => setFallbackElapsed((value) => value + 1), 1000);
    return () => window.clearInterval(timer);
  }, [hasWatchClock, vod, url, reloadKey]);

  const reload = () => {
    if (onReload) {
      reportClockRecovery("manual-retry");
      onReload();
    } else {
      pendingReloadCauseRef.current = "manual-reload";
      reportClockRecovery("manual-reload");
      setReloadKey((value) => value + 1);
    }
  };

  const togglePip = async () => {
    const video = videoRef.current;
    if (!pipSupported || typeof video?.requestPictureInPicture !== "function") return;
    try {
      if (document.pictureInPictureElement) await document.exitPictureInPicture();
      else await video.requestPictureInPicture();
    } catch {
      // WebView 可能因视频尚未就绪或系统策略拒绝切换。
    }
  };

  const playbackPct = durationMs && durationMs > 0 ? Math.min(100, ((scrubMs ?? positionMs) / durationMs) * 100) : 0;
  const droppedText = formatDroppedFrames(stats);
  const qualityRows = quality
    ? buildQualityMenuRows(quality.options, quality.value, t("watch.qn.auto"))
    : [];
  const lineRows = lines ? buildLineRows(lines.options, lines.value) : [];
  const selectedQualityRow = qualityRows.find((row) => row.selected) ?? null;
  const selectedLineRow = lineRows.find((row) => row.selected) ?? null;
  const actualFullName = quality?.actual?.trim() ?? "";
  const displayedActual = frameConfirmed && actualFullName ? actualFullName : "";
  const actualShortName = displayedActual
    ? quality?.actualShort?.trim() || qualityShortText(displayedActual) || displayedActual
    : "";
  const lowerQuality = Boolean(
    quality &&
      displayedActual &&
      shouldShowLowerQuality({
        confirmed: frameConfirmed,
        selectedValue: quality.value,
        relation: quality.relation,
      }),
  );
  const lowerTargetName =
    quality?.target?.trim() ||
    (quality && quality.value !== 0 && selectedQualityRow && !selectedQualityRow.auto
      ? selectedQualityRow.label.trim()
      : "");
  const qualityTriggerLabel = displayedActual
    ? actualShortName
    : t("watch.playback.quality");
  const qualityAriaLabel = displayedActual
    ? lowerQuality && lowerTargetName
      ? t("watch.playback.lowerAria", { actual: displayedActual, target: lowerTargetName })
      : t("watch.playback.qualityAria", { actual: displayedActual })
    : t("watch.playback.qualityPending");
  const relationNotice = quality
    ? qualityRelationPresentation({
        confirmed: Boolean(displayedActual),
        selectedValue: quality.value,
        relation: quality.relation,
        reasonText: quality.reasonText,
        differentText: t("watch.playback.different"),
        higherText: t("watch.playback.higher"),
      })
    : null;
  const infoRows = playbackInfoRows({
    confirmed: frameConfirmed,
    width: stats.width,
    height: stats.height,
    kbps: stats.kbps,
    kbpsKind: stats.kbpsKind,
    droppedText,
    codec: quality?.codec,
    format: quality?.format,
  });
  const resolutionRow = infoRows.find((row) => row.key === "resolution") ?? null;
  const detailRows = infoRows.filter((row) => row.key !== "resolution");
  const preferredLineLabel = selectedLineRow
    ? selectedLineRow.label.trim() ||
      (selectedLineRow.value === null
        ? t("watch.lineAuto")
        : t("watch.playback.lineUnavailable"))
    : lines?.value == null
      ? t("watch.lineAuto")
      : t("watch.playback.lineUnavailable");
  const actualLineLabel = lines?.actual?.trim() ?? "";
  const lineFallbackNotice = lines?.fallbackText?.trim() ?? "";
  const menuQuality = quality && !vod ? quality : null;
  const menuLines = menuQuality && lines ? lines : null;
  const qualityItems: DropdownItem[] = [];
  if (menuQuality) {
    if (lineMode && menuLines) {
      qualityItems.push({
        key: "quality:back",
        label: t("watch.playback.quality"),
        icon: <ChevronLeft size={15} strokeWidth={1.8} />,
        keepOpen: true,
        onSelect: () => setLineMode(false),
      });
      for (const row of lineRows) {
        qualityItems.push({
          key: row.key,
          label: row.label,
          hint: row.hint,
          disabled: row.disabled,
          icon: row.selected ? <Check size={15} className="text-accent-text" /> : <span />,
          onSelect: row.disabled
            ? undefined
            : () => {
                menuLines.onChange(row.value);
                setLineMode(false);
              },
        });
      }
    } else {
      for (const row of qualityRows) {
        qualityItems.push({
          key: row.key,
          label: row.label,
          hint: row.hint,
          disabled: row.disabled,
          icon: row.selected ? <Check size={15} className="text-accent-text" /> : <span />,
          onSelect: row.disabled ? undefined : () => menuQuality.onChange(row.value),
        });
      }
      if (menuLines && menuLines.options.length > 0) {
        qualityItems.push({
          key: "line",
          label: t("watch.line"),
          hint: preferredLineLabel,
          separatorBefore: true,
          icon: <ChevronRight size={15} strokeWidth={1.8} />,
          keepOpen: true,
          onSelect: () => setLineMode(true),
        });
      }
    }
  }

  const qualityFooter = menuQuality ? (
    lineMode && menuLines ? (
      <div className="player-quality-footer">
        <div className="player-quality-row">
          <span className="player-quality-row__label">{t("watch.playback.linePreferred")}</span>
          <span className="player-quality-row__value">{preferredLineLabel}</span>
        </div>
        {actualLineLabel ? (
          <div className="player-quality-row">
            <span className="player-quality-row__label">{t("watch.playback.lineActual")}</span>
            <span className="player-quality-row__value">{actualLineLabel}</span>
          </div>
        ) : null}
        {menuLines.sourceHint ? <p className="player-quality-note">{menuLines.sourceHint}</p> : null}
        {lineFallbackNotice ? <p className="player-quality-note">{lineFallbackNotice}</p> : null}
      </div>
    ) : (
      <div className="player-quality-footer">
        <div className="player-quality-row">
          <span className="player-quality-row__label">{t("watch.playback.nowPlaying")}</span>
          <span className="player-quality-row__value">
            {displayedActual || t("watch.playback.checking")}
          </span>
        </div>
        {relationNotice?.kind === "lower" ? (
          <div className="player-quality-row player-quality-row--lower">
            <span className="player-quality-row__label">{t("watch.playback.lower")}</span>
            <span className="player-quality-row__value">{relationNotice.text}</span>
          </div>
        ) : relationNotice?.kind === "note" ? (
          <p className="player-quality-note">{relationNotice.text}</p>
        ) : null}
        {resolutionRow ? (
          <div className="player-quality-row">
            <span className="player-quality-row__label">{t("watch.playback.resolution")}</span>
            <span className="player-quality-row__value">{resolutionRow.value}</span>
          </div>
        ) : null}
        {detailRows.length > 0 ? (
          <>
            <button
              type="button"
              className="player-quality-details-toggle"
              aria-expanded={detailsOpen}
              onClick={() => setDetailsOpen((value) => !value)}
            >
              <span>{t("watch.playback.info")}</span>
              <ChevronDown
                size={14}
                strokeWidth={1.8}
                aria-hidden
                className={cx("transition-transform duration-150", detailsOpen && "rotate-180")}
              />
            </button>
            {detailsOpen ? (
              <div className="player-quality-details">
                {detailRows.map((row) => (
                  <div key={row.key} className="player-quality-row">
                    <span className="player-quality-row__label">
                      {t(`watch.playback.${row.key}`)}
                    </span>
                    <span className="player-quality-row__value">{row.value}</span>
                  </div>
                ))}
              </div>
            ) : null}
          </>
        ) : null}
      </div>
    )
  ) : null;

  // 切换画质/线路子视图后把焦点拉回菜单首项，Esc 退回/关闭由菜单与 WatchPage 逐级处理。
  useEffect(() => {
    if (!qualityOpen) {
      previousLineModeRef.current = false;
      return;
    }
    if (previousLineModeRef.current === lineMode) return;
    previousLineModeRef.current = lineMode;
    const menu = qualityMenuRef.current;
    const target = menu?.querySelector<HTMLElement>(
      '[role="menuitem"]:not([aria-disabled="true"])',
    );
    if (!target) return;
    target.focus({ preventScroll: true });
    target.scrollIntoView({ block: "nearest", inline: "nearest" });
  }, [lineMode, qualityOpen]);

  const floatingSettings = liveWorkspace;
  const settingsPortalHost =
    floatingSettings && prefsOpen
      ? (domFullscreenActive
          ? shellRef.current
          : shellRef.current?.closest<HTMLElement>("[data-app-shell]") ?? null)
      : null;
  const floatingSettingsStyle: CSSProperties = settingsPlacement
    ? {
        position: "fixed",
        zIndex: 60,
        left: settingsPlacement.left,
        width: settingsPlacement.width,
        maxHeight: settingsPlacement.maxHeight,
        ...(settingsPlacement.side === "above"
          ? { bottom: settingsPlacement.bottom ?? 0 }
          : { top: settingsPlacement.top ?? 0 }),
      }
    : { position: "fixed", zIndex: 60, left: 0, top: 0, visibility: "hidden", pointerEvents: "none" };

  return (
    <div
      ref={shellRef}
      data-player-shell=""
      role="group"
      aria-label={t(vod ? "media.replayVideo" : "watch.liveVideo")}
      onPointerEnter={wakeChrome}
      onPointerMove={wakeChrome}
      onPointerLeave={hideChrome}
      className="player-shell relative h-full w-full overflow-hidden bg-black"
    >
      {/* WebView2 会用“无法播放媒体”覆盖无原生控件的 video 名称。
          由外层分组提供名称，只从无障碍树移除画布，保留下方所有自定义控件。 */}
      {/* 不要把 url 放进 key：每 3 分钟换窗都会销毁 <video>，强制退出画中画
          并闪黑屏；换源交给 hls effect。只有卡死自救才重挂元素。 */}
      <video
        key={reloadKey}
        ref={videoRef}
        aria-hidden="true"
        muted={muted}
        playsInline
        className={fit === "cover" ? "h-full w-full object-cover" : "h-full w-full object-contain"}
        onPlay={() => setPlaying(true)}
        onPlaying={(event) => {
          if (event.currentTarget !== videoRef.current) return;
          if (pausedFrameActiveRef.current) clearPausedFrame();
          setPlaying(true);
          onPlayingChange?.(true);
          clockPlay(event.currentTarget);
          if (localMetaRef.current.vod) {
            initialSeekGuardRef.current = false;
            programmaticSeekTargetRef.current = null;
            const position =
              readPositionMs(event.currentTarget) ??
              localMetaRef.current.startMs + event.currentTarget.currentTime * 1000;
            emitWatchUpdate(continuityRef.current!.play(position));
          }
        }}
        onLoadedMetadata={(event) => {
          const duration = event.currentTarget.duration;
          if (Number.isFinite(duration) && duration > 0) setMediaDuration(duration);
        }}
        onDurationChange={(event) => {
          const duration = event.currentTarget.duration;
          if (Number.isFinite(duration) && duration > 0) setMediaDuration(duration);
        }}
        onSeeking={(event) => {
          if (event.currentTarget !== videoRef.current) return;
          if (localMetaRef.current.vod) {
            const programmaticTarget = programmaticSeekTargetRef.current;
            const isProgrammatic =
              programmaticTarget !== null &&
              Math.abs(event.currentTarget.currentTime - programmaticTarget) < 0.75;
            if (isInitialFrameAlignment(
              event.currentTarget.currentTime, seekFloorRef.current, localSeekTargetRef.current,
            )) {
              // 部分直播首帧有音画偏移，WebView 会在 playing 之后补发小幅定位。
              programmaticSeekTargetRef.current = event.currentTarget.currentTime;
            } else if (!isProgrammatic) {
              programmaticSeekTargetRef.current = null;
              if (!initialSeekGuardRef.current) {
                emitWatchUpdate(continuityRef.current!.seekStart());
              }
            }
          }
          const binding = clockBindingRef.current;
          if (!binding) return;
          binding.seekStart(clockNow());
          syncLiveElapsedDisplay();
          reportClockState("seeking");
        }}
        onSeeked={(event) => {
          if (event.currentTarget !== videoRef.current) return;
          if (replayStartRef.current && !replayStartRef.current.aligned()) return;
          // 关键帧回退时 currentTime 可能比目标略早；先修正进度基准，
          // 否则暂停拖动后进度条会继续按旧 seekFloor 卡住/回弹。
          const current = event.currentTarget.currentTime;
          if (Number.isFinite(current) && current + 0.25 < seekFloorRef.current) {
            seekFloorRef.current = current;
          }
          localSeekTargetRef.current = null;
          const binding = clockBindingRef.current;
          if (binding) {
            const info = rememberVideoSample(event.currentTarget);
            const stillPlaying =
              !event.currentTarget.paused &&
              !event.currentTarget.ended &&
              event.currentTarget.readyState >= 2;
            binding.seeked(clockNow(), info.mediaSec, info.rate, stillPlaying);
            syncLiveElapsedDisplay();
            reportClockState(stillPlaying ? "playing" : "paused", event.currentTarget);
          }
          const position = readPositionMs(event.currentTarget);
          if (position === undefined) return;
          setPositionMs(position);
          if (!scrubbingRef.current) setScrubMs(null);
          onPositionChange?.(position);
          if (localMetaRef.current.vod) {
            const programmaticTarget = programmaticSeekTargetRef.current;
            const isProgrammatic =
              programmaticTarget !== null &&
              Math.abs(event.currentTarget.currentTime - programmaticTarget) < 0.75;
            if (isProgrammatic) {
              programmaticSeekTargetRef.current = null;
            } else if (!initialSeekGuardRef.current) {
              const stillPlaying =
                !event.currentTarget.paused &&
                !event.currentTarget.ended &&
                event.currentTarget.readyState >= 2;
              emitWatchUpdate(
                continuityRef.current!.seeked(
                  localMetaRef.current.startMs + event.currentTarget.currentTime * 1000,
                  stillPlaying,
                ),
              );
            }
          }
          // 本次定位已经在视频元素完成。回调会更新弹幕游标，不能再次定位，
          // 否则会重置观看进度，导致正常播完第一段也无法连播。
          if (onSeeked) {
            skipRevisionSeekRef.current = true;
            onSeeked();
          }
        }}
        onPause={(event) => {
          if (event.currentTarget !== videoRef.current) return;
          setPlaying(false);
          clockFreeze("paused", event.currentTarget);
          onPlayingChange?.(false);
          if (localMetaRef.current.vod) emitWatchUpdate(continuityRef.current!.pause());
        }}
        onWaiting={(event) => {
          if (event.currentTarget !== videoRef.current) return;
          clockFreeze("buffering", event.currentTarget);
          onPlayingChange?.(false);
        }}
        onRateChange={(event) => {
          if (event.currentTarget !== videoRef.current) return;
          const info = rememberVideoSample(event.currentTarget);
          if (localMetaRef.current.vod) playbackRateChangeRef.current?.(info.rate);
          const binding = clockBindingRef.current;
          if (!binding) return;
          binding.rateChange(clockNow(), info.mediaSec, info.rate);
          syncLiveElapsedDisplay();
        }}
        onError={(event) => {
          if (event.currentTarget !== videoRef.current) return;
          clockFreeze("error", event.currentTarget);
          onPlayingChange?.(false);
          if (localMetaRef.current.vod) emitWatchUpdate(continuityRef.current!.interrupt());
        }}
        onTimeUpdate={(event) => {
          if (event.currentTarget !== videoRef.current) return;
          const next = readPositionMs(event.currentTarget);
          if (next === undefined) return;
          setPositionMs(next);
          onPositionChange?.(next);
          clockSample(event.currentTarget);
          if (
            localMetaRef.current.vod &&
            !initialSeekGuardRef.current &&
            !event.currentTarget.paused &&
            !event.currentTarget.seeking &&
            !event.currentTarget.ended
          ) {
            emitWatchUpdate(
              continuityRef.current!.progress(
                localMetaRef.current.startMs + event.currentTarget.currentTime * 1000,
              ),
            );
          }
        }}
        onEnded={(event) => {
          if (event.currentTarget !== videoRef.current) return;
          if (replayStartRef.current && !replayStartRef.current.aligned()) return;
          setPlaying(false);
          clockFreeze("ended", event.currentTarget);
          let continueAt: number | null = null;
          let actualEndMs = windowEndMs;
          if (vod && onSeek && durationMs !== undefined) {
            // 用名义窗口终点与实际媒体时长的较大值续窗：GOP 多出 1–2 秒时
            // 跳过已播尾帧，略短于 180s 时仍越过后端 contains() 边界进入下一窗口。
            actualEndMs = Number.isFinite(event.currentTarget.duration)
              ? startMs + event.currentTarget.duration * 1000
              : windowEndMs;
            const next = Math.min(durationMs, Math.max(windowEndMs, actualEndMs));
            if (next < durationMs) continueAt = next;
          }
          if (!vod) {
            onPlayingChange?.(false);
            return;
          }
          // 只有最后窗口自然结束才报告整段播完；内部续窗只登记下一窗口的连续衔接。
          if (event.currentTarget.error) {
            emitWatchUpdate(continuityRef.current!.interrupt());
          } else {
            const result = continuityRef.current!.endWindow(
              continueAt !== null ? actualEndMs : localMetaRef.current.durationMs,
              continueAt,
            );
            emitWatchUpdate(result.update);
            if (result.finished) continuityCallbacksRef.current.onClipFinished?.(result.finished);
          }
          if (continueAt !== null && onSeek) {
            onSeek(continueAt, { startPaused: false });
            return;
          }
          onPlayingChange?.(false);
        }}
        onClick={handleStageClick}
        onDoubleClick={() => {
          window.clearTimeout(clickTimer.current);
          if (workspaceFullscreen && dismissedOnClick.current) return;
          if (resolveStageClickAction({ prefsOpen, qualityOpen }) === "dismiss-overlays") {
            dismissOverlays();
            return;
          }
          fullscreen();
        }}
      />

      {!vod ? (
        <canvas
          ref={pausedFrameCanvasRef}
          data-paused-frame
          aria-hidden="true"
          className={cx(
            "pointer-events-none absolute inset-0 z-[1] h-full w-full",
            fit === "cover" ? "object-cover" : "object-contain",
            !hasPausedFrame && "hidden",
          )}
        />
      ) : null}

      {/* 弹幕层在视频之上、控件之下：不拦截点击，全屏时也保留；只覆盖画面本身。 */}
      {overlay ? (
        <div
          className="pointer-events-none absolute z-[5]"
          style={box ?? { left: 0, top: 0, width: "100%", height: "100%" }}
        >
          {typeof overlay === "function" ? overlay(readPositionMs) : overlay}
        </div>
      ) : null}

      {columnChat?.messages && box && frameConfirmed && !qualityOpen && !prefsOpen && !volOpen && (
        <ColumnOverlay box={box} messages={columnChat.messages} />
      )}

      {/* 剧院模式：WebView 拦下自动播放时画面是静止的，给一个明确的起播入口。 */}
      {hotkeys && !playing && (stats.width > 0 || hasPausedFrame) ? (
        <button
          type="button"
          onClick={() => {
            if (resolveStageClickAction({ prefsOpen, qualityOpen }) === "dismiss-overlays") {
              dismissOverlays();
              return;
            }
            toggle();
            wakeChrome();
          }}
          aria-label={t("media.play")}
          className="absolute inset-0 z-[6] flex items-center justify-center bg-black/15 transition-colors hover:bg-black/25"
        >
          <span className="grid h-16 w-16 place-items-center rounded-full border border-white/15 bg-black/55 text-white shadow-[var(--shadow-media)] backdrop-blur-sm">
            <svg viewBox="0 0 24 24" width="30" height="30" fill="currentColor" aria-hidden className="translate-x-[2px]">
              <path d="M8 5.14v13.72c0 .86.94 1.4 1.68.96l10.4-6.86a1.15 1.15 0 0 0 0-1.92L9.68 4.18A1.15 1.15 0 0 0 8 5.14Z" />
            </svg>
          </span>
        </button>
      ) : null}

      {stats.width === 0 && !hasPausedFrame ? (
        <div className="pointer-events-none absolute inset-0 flex flex-col items-center justify-center gap-2 bg-black/30">
          <span className="h-5 w-5 animate-spin rounded-full border-2 border-white/20 border-t-accent" />
          <span className="text-caption text-white/55">{t("watch.buffering")}</span>
        </div>
      ) : null}

      {/* 弹幕设置：298px 主题玻璃浮层，主面板与高级设置共用同一锚点。
          直播工作区经 portal 固定到观看区可见处，小格不被播放器高度裁剪；回放保持原锚点。 */}
      {supportsDanmaku && floatingSettings && settingsPortalHost && prefsOpen
        ? createPortal(
            <motion.div
              ref={settingsLayerRef}
              className="dm-settings-anchor dm-settings-anchor--floating"
              style={floatingSettingsStyle}
              initial={reducedMotion ? false : { opacity: 0, y: 5, scale: 0.97 }}
              animate={{ opacity: 1, y: 0, scale: 1 }}
              transition={reducedMotion ? { duration: 0 } : { type: "spring", stiffness: 520, damping: 44 }}
            >
              <DanmakuSettingsPanel
                column={columnChat?.settings}
                identityPending={danmakuIdentityPending}
                portalContainer={portalContainer}
                onClose={() => {
                  settingsEscapeCloseRef.current = true;
                  setPrefsOpen(false);
                }}
              />
            </motion.div>,
            settingsPortalHost,
          )
        : null}
      {supportsDanmaku && !(floatingSettings && settingsPortalHost && prefsOpen) ? (
        <AnimatePresence>
          {prefsOpen && !(floatingSettings && settingsPortalHost) ? (
            <motion.div
              ref={settingsLayerRef}
              className="dm-settings-anchor absolute bottom-[38px] right-[18px] z-30"
              initial={reducedMotion ? false : { opacity: 0, y: 5, scale: 0.97 }}
              animate={{ opacity: 1, y: 0, scale: 1 }}
              exit={{ opacity: 0, y: 3, scale: 0.985, transition: { duration: 0.16 } }}
              transition={reducedMotion ? { duration: 0 } : { type: "spring", stiffness: 520, damping: 44 }}
            >
              <DanmakuSettingsPanel
                column={columnChat?.settings}
                identityPending={danmakuIdentityPending}
                portalContainer={portalContainer}
                onClose={() => {
                  settingsEscapeCloseRef.current = true;
                  setPrefsOpen(false);
                }}
              />
            </motion.div>
          ) : null}
        </AnimatePresence>
      ) : null}

      {/* 控制条：对齐 B 站网页直播：56px 渐变底、30px 图标、左右两组。 */}
      <div
        onPointerEnter={() => {
          window.clearTimeout(chromeTimer.current);
          setChromeVisible(true);
        }}
        onPointerLeave={wakeChrome}
        onPointerMove={(event) => event.stopPropagation()}
        className={cx(
          "player-controls absolute inset-x-0 bottom-0 z-20 h-14 select-none bg-gradient-to-t from-black/70 to-transparent transition-[opacity,transform] duration-200",
          chromeShown ? "pointer-events-auto translate-y-0 opacity-100" : "pointer-events-none translate-y-1 opacity-0 has-[:focus-visible]:pointer-events-auto has-[:focus-visible]:translate-y-0 has-[:focus-visible]:opacity-100",
        )}
      >
        {vod ? (
          <div className="absolute inset-x-3 top-1.5 flex h-3 items-center">
            <div className="absolute inset-x-0 h-[3px] overflow-hidden rounded-full bg-white/15">
              <div className="h-full rounded-full bg-accent transition-[width] duration-150" style={{ width: playbackPct + "%" }} />
            </div>
            <span
              className="pointer-events-none absolute top-1/2 h-2.5 w-2.5 -translate-x-1/2 -translate-y-1/2 rounded-full bg-white shadow-[var(--shadow-player-knob)]"
              style={{ left: `${playbackPct}%` }}
            />
            <input
              type="range"
              min={0}
              max={durationMs ?? 0}
              step={1000}
              value={Math.round(Math.min(scrubMs ?? positionMs, durationMs ?? 0))}
              onPointerDown={(event) => {
                scrubbingRef.current = true;
                try {
                  event.currentTarget.setPointerCapture?.(event.pointerId);
                } catch {
                  // 合成事件没有真实 pointerId，捕获失败时仍由普通事件收尾。
                }
              }}
              onKeyDown={() => {
                scrubbingRef.current = true;
              }}
              onChange={(event) => scrub(Number(event.target.value))}
              onPointerUp={(event) => {
                try {
                  if (event.currentTarget.hasPointerCapture?.(event.pointerId)) {
                    event.currentTarget.releasePointerCapture?.(event.pointerId);
                  }
                } catch {
                  // 指针捕获释放失败不影响提交 scrub 结果。
                }
                commitScrub();
              }}
              onPointerCancel={(event) => {
                try {
                  if (event.currentTarget.hasPointerCapture?.(event.pointerId)) {
                    event.currentTarget.releasePointerCapture?.(event.pointerId);
                  }
                } catch {
                  // 取消事件同样只需提交现有 scrub 值。
                }
                commitScrub();
              }}
              onLostPointerCapture={() => {
                if (scrubbingRef.current) commitScrub();
              }}
              onKeyUp={commitScrub}
              onBlur={commitScrub}
              aria-label={t("media.progress")}
              className="absolute inset-x-0 h-3 w-full cursor-pointer appearance-none bg-transparent opacity-0"
            />
          </div>
        ) : null}

        <div className="player-controls__area">
          <PlayerButton
            label={playing ? t("watch.pause") : t("watch.play")}
            className="player-controls__button"
            onClick={toggle}
          >
            {playing ? <PauseIcon /> : <PlayIcon />}
          </PlayerButton>

          <PlayerButton label={t("watch.reload")} className="player-controls__button" onClick={reload}>
            <ReloadIcon />
          </PlayerButton>

          <div
            ref={volumeWrapperRef}
            data-player-volume=""
            data-volume-open={volOpen ? "true" : undefined}
            className="player-controls__volume"
            onMouseEnter={() => setVolOpen(true)}
            onMouseLeave={() => setVolOpen(false)}
            onFocusCapture={() => {
              if (volumeSuppressFocusRef.current) return;
              setVolOpen(true);
            }}
            onBlurCapture={(event) => {
              if (!event.currentTarget.contains(event.relatedTarget as Node | null)) setVolOpen(false);
            }}
          >
            <PlayerButton
              label={muted ? t("watch.muted") : t("watch.audioOn")}
              className="player-controls__button"
              onClick={toggleMute}
            >
              <VolumeIcon muted={muted} />
            </PlayerButton>
            <AnimatePresence>
              {volOpen ? (
                <motion.div
                  className="absolute bottom-full left-1/2 z-40 pb-0.5"
                  style={{ x: "-50%" }}
                  initial={reducedMotion ? false : { opacity: 0, y: 5, scale: 0.97 }}
                  animate={{ opacity: 1, y: 0, scale: 1 }}
                  exit={{ opacity: 0, y: 3, scale: 0.985, transition: { duration: 0.16 } }}
                  transition={reducedMotion ? { duration: 0 } : { type: "spring", stiffness: 520, damping: 44 }}
                >
                  <div ref={volumePopoverRef} className="player-volume-popover">
                    <span className="player-volume-popover__value">{Math.round(volume * 100)}</span>
                    <VolumeSlider volume={volume} onChange={onVolumeChange} label={t("watch.audioOn")} />
                  </div>
                </motion.div>
              ) : null}
            </AnimatePresence>
          </div>

          <span className="player-controls__time" data-vod={vod ? "" : undefined}>
            {vod
              ? clock(scrubMs ?? positionMs) + " / " + clock(durationMs ?? 0)
              : clock(hasWatchClock ? liveElapsedMs : fallbackElapsed * 1000)}
          </span>

          <div className="player-controls__right">
            {menuQuality ? (
              <DropdownMenu
                variant="video"
                size="sm"
                side="top"
                align="end"
                label={qualityTriggerLabel}
                ariaLabel={qualityAriaLabel}
                items={qualityItems}
                icon={
                  lowerQuality ? (
                    <span className="player-controls__quality-arrow" aria-hidden="true">
                      ↓
                    </span>
                  ) : undefined
                }
                iconClassName="player-controls__quality-icon"
                active={lowerQuality}
                wrapItems
                footer={qualityFooter}
                contentRef={qualityMenuRef}
                onEscapeKeyDown={(event) => {
                  if (!lineMode) return;
                  event.preventDefault();
                  setLineMode(false);
                }}
                portalContainer={portalContainer}
                morphLabel={false}
                className="player-controls__quality"
                onOpenChange={(open) => {
                  setQualityOpen(open);
                  setLineMode(false);
                  if (!open) setDetailsOpen(false);
                  if (open) {
                    setPrefsOpen(false);
                    onMenuOpen?.();
                  }
                }}
              />
            ) : null}

            <PlayerButton
              label={t("watch.pip")}
              className="player-controls__button"
              onClick={togglePip}
              disabled={!pipSupported}
            >
              <PipIcon />
            </PlayerButton>

            {supportsDanmaku && <><PlayerButton
              label={danmakuToggleLabel ?? (danmakuEnabled ? t("watch.danmakuHide") : t("watch.danmakuShow"))}
              active={danmakuEnabled}
              activeAppearance="icon"
              disabled={!onToggleDanmaku}
              className="player-controls__button"
              onClick={onToggleDanmaku}
            >
              <DanmakuSwitchIcon enabled={danmakuEnabled} />
            </PlayerButton>

            <PlayerButton
              buttonRef={settingsButtonRef}
              label={t("watch.danmakuSettings")}
              active={prefsOpen}
              activeAppearance="icon"
              className={cx("player-controls__button", prefsOpen && "is-selected")}
              onClick={() => {
                setQualityOpen(false);
                const next = !prefsOpen;
                if (next && liveWorkspace) setSettingsPlacement(measureSettingsPlacement());
                else if (!next) setSettingsPlacement(null);
                setPrefsOpen(next);
                if (!next) settingsButtonRef.current?.focus({ preventScroll: true });
              }}
            >
              <DanmakuToggleIcon enabled />
            </PlayerButton></>}

            {onToggleFit ? (
              <PlayerButton
                label={fit === "cover" ? t("watch.fitContain") : t("watch.fitCover")}
                active={fit === "cover"}
                activeAppearance="icon"
                className={cx("player-controls__button", fit === "cover" && "is-selected")}
                onClick={onToggleFit}
              >
                {fit === "cover" ? (
                  <Expand size={22} strokeWidth={1.8} aria-hidden />
                ) : (
                  <Scan size={22} strokeWidth={1.8} aria-hidden />
                )}
              </PlayerButton>
            ) : null}

            <PlayerButton
              label={fullscreenActive ? t("watch.exitFullscreen") : t("watch.fullscreen")}
              className="player-controls__button"
              onClick={fullscreen}
            >
              {fullscreenActive ? (
                <Minimize2 size={22} strokeWidth={1.8} aria-hidden />
              ) : (
                <Maximize2 size={22} strokeWidth={1.8} aria-hidden />
              )}
            </PlayerButton>
          </div>
        </div>
      </div>

    </div>
  );
}
