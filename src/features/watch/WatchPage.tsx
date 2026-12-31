import { subscribeActivity, windowActive } from "../../lib/windowActivity";
import { soopSourceHint } from "../../lib/soopSource";
import { isSoopRoomPasswordErrorCode } from "../../lib/soopRoomPassword";
import { listenForDrag } from "./pointerDrag";
import { layerHandlesKey } from "../../lib/keyboard";
import {
  DOM_FULLSCREEN_EXIT_GRACE_MS,
  documentFullscreenElement,
  exitDocumentFullscreen,
  resolveFullscreenEscapeAction,
} from "../../lib/fullscreenCompat";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type PointerEvent as ReactPointerEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { createPortal } from "react-dom";
import { Check, Captions, MessageSquareText, PanelsTopLeft } from "lucide-react";
import EmptyArt from "../../components/ui/EmptyArt";
import InlineEmpty from "../../components/ui/InlineEmpty";
import { ScrollArea } from "../../components/arc/scroll-area/scroll-area";
import { SearchField } from "../../components/arc/search-field/search-field";
import { PageShell } from "../../components/ui/PageShell";
import { DropdownMenu, type DropdownItem } from "../../components/arc/dropdown-menu/dropdown-menu";
import { formatPlaybackError, formatViewFailure } from "./playbackErrorText";
import { sanitizeDisplayText } from "../../lib/describeError";
import { useNotify } from "../../lib/notify";
import AddRoomDialog from "../monitor/AddRoomDialog";
import { SoopSignInDialog } from "../settings/SoopSignIn";
import { SoopRoomPassword } from "../monitor/SoopRoomPassword";
import DanmakuCanvas from "./DanmakuCanvas";
import { ColumnDock, type ColumnMessages } from "./ColumnDanmaku";
import { columnLayout, createColumnReader, isColumnLayout, type ChatPlacement, type ColumnSettings, type ReadingPosition } from "./columnChat";
import { chatLayoutKey, chatLayoutTree, supportsSlotChat, visibleChatRooms, selectSingleListPlacement, singleListCanvasVisible, toggleSingleList, type SingleDanmakuListMode } from "./watchChatMode";
import DanmakuList from "./DanmakuList";
import { canShowDanmakuList, createLiveDanmaku } from "./liveDanmaku";
import { useSecondsLeft } from "../../lib/countdown";
import { useDanmakuPrefs } from "../../lib/danmakuPrefs";
import Player, { PlayerButton } from "./Player";
import SplitStage, { type DragPayload, type DropZone, type SplitStageHandle } from "./SplitStage";
import {
  beginDragTrack,
  buildTree,
  computeLayout,
  layoutVariant,
  leafCount,
  moveDragTrack,
  parseLayout,
  portraitTree,
  resolveDragSwap,
  serializeLayout,
  type DragTrack,
  type LayoutVariant,
  type SplitNode,
} from "./split";
import { createViewSnapshots, startWatchMountSync } from "./watchMount";
import { createWorkspaceFullscreen } from "./workspaceFullscreen";
import { WatchClockStore } from "./watchClock";
import {
  WatchDiagnostics,
  classifySourceReload,
  type SourceReloadSnapshot,
  type WatchReloadCause,
} from "./watchDiagnostics";
import { Button, cx } from "../../components/ui/Controls";
import { MEDIA_CORNER_BADGE_SURFACE } from "../../components/ui/mediaBadge";
import { LayoutGlyph, type LayoutKind } from "../../components/ui/LayoutGlyph";
import {
  isTauri,
  layoutGet,
  onDanmakuBatch,
  onRoomChanged,
  onRoomsChanged,
  onViewChanged,
  roomStreamOptions,
  roomsList,
  viewClose,
  viewOpen,
  viewReplace,
  viewRetry,
  viewSetLine,
  viewSetQuality,
  viewSlots,
  viewPlaybackFeedback,
  type LineInfo,
  type QualityInfo,
  type RoomView,
  type ViewSlotInfo,
} from "../../lib/ipc";
import {
  WatchRequestGate,
  buildWatchActualCodec,
  buildWatchActualFormat,
  buildWatchActualLabels,
  buildWatchLineDisplay,
  buildWatchQualityOptions,
  buildWatchQualityReasonText,
  buildWatchQualityTarget,
  findWatchTargetQuality,
  nextOptionsRefreshState,
  optionsResponseApplies,
  playbackFeedbackTarget,
  publishedWatchOptions,
  streamOptionsKey,
  watchSourceKey,
  type WatchOptionsCursor,
  type WatchOptionsRequest,
  type WatchTextRuntime,
} from "./watchQuality";
import { applyRoomOpen } from "./split";
import { runViewTransition, saveWatchLayout, whenViewsIdle, whenWatchLayoutSaved } from "../../lib/viewLifecycle";
import { useWatchPrefs } from "../../lib/watchPrefs";
import { RoomViewSync } from "../monitor/roomViewPatch";
import { confirmedRoomTitle, displayRoomTitle, isLiveTitleMissing } from "../monitor/roomTitleState";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { listen } from "@tauri-apps/api/event";
import { invoke } from "../../lib/invoke";
import { logUi } from "../../lib/uiLog";
import { isProxyError } from "../../lib/appNoticeFormat";
import VirtualRows, { byRoom } from "../../components/ui/VirtualRows";
import PlatformPreview from "../../components/ui/PlatformPreview";

const MAX_SLOTS = 4;

const ignoreColumnPlacement = () => {};

/** 远端头像统一经 platformImage 解析；未解析/失败/过期只显示占位，不回填远端地址。 */
function RemoteAvatar({
  platform,
  url,
  className,
  fallback = null,
}: {
  platform: string;
  url: string | null | undefined;
  className: string;
  fallback?: ReactNode;
}) {
  return (
    <PlatformPreview platform={platform} url={url} kind="avatar" className={className} fallback={fallback} />
  );
}

type DanmakuConnectionStatus =
  | "connected"
  | "connected_unverified"
  | "connecting"
  | "disconnected"
  | "proxy_config"
  | "proxy_restricted"
  | "proxy_unavailable";

const DANMAKU_FAULT_KEYS: Record<string, string> = {
  disconnected: "watch.danmakuStatus.disconnected",
  proxy_config: "watch.danmakuStatus.proxyConfig",
  proxy_restricted: "watch.danmakuStatus.proxyRestricted",
  proxy_unavailable: "watch.danmakuStatus.proxyUnavailable",
};

/** 观看弹幕连接状态：先订阅失效事件再取快照，只查询当前房间，失败静默走占位。 */
function useDanmakuConnection(roomId: string, enabled: boolean): DanmakuConnectionStatus | null {
  const [status, setStatus] = useState<DanmakuConnectionStatus | null>(null);
  useEffect(() => {
    if (!enabled || !roomId || !isTauri()) {
      setStatus(null);
      return;
    }
    let alive = true;
    let disposed = false;
    let seq = 0;
    let off: (() => void) | null = null;
    setStatus(null);
    const read = () => {
      const id = ++seq;
      void invoke<string>("danmaku_connection_status", { roomId })
        .then((next) => {
          if (alive && id === seq) setStatus(next as DanmakuConnectionStatus);
        })
        .catch(() => {
          if (alive && id === seq) setStatus(null);
        });
    };
    void listen("danmaku://connection", () => {
      if (alive) read();
    })
      .then((unlisten) => {
        if (disposed) unlisten();
        else {
          off = unlisten;
          read();
        }
      })
      .catch(() => {
        if (!disposed) read();
      });
    return () => {
      alive = false;
      disposed = true;
      seq += 1;
      off?.();
    };
  }, [roomId, enabled]);
  return status;
}

export type WatchSeed = { ids: string[]; nonce: number; kind?: LayoutKind };

type Props = {
  loadingFallback: ReactNode;
  /** 从监控页多选进入时带过来的房间；nonce 变化才会重新应用。 */
  seed?: WatchSeed | null;
  /** 应用完立刻通知上层清空 seed，避免切回本页时又覆盖一次。 */
  onSeedApplied?: (nonce: number) => void;
  /** 全屏时上层要收起顶栏；退出全屏再放回来。 */
  onImmersiveChange?: (immersive: boolean) => void;
};

export default function WatchPage({ loadingFallback, seed, onSeedApplied, onImmersiveChange }: Props) {
  const { t } = useTranslation();
  // 播放器面板的修改是整页临时的：离开观看页就恢复全局默认，不带给回放/下次启动。
  useEffect(() => () => useDanmakuPrefs.getState().resetOverride(), []);
  const [rooms, setRooms] = useState<RoomView[]>([]);
  const [roomSync] = useState(() => new RoomViewSync());
  const [slots, setSlots] = useState<ViewSlotInfo[]>([]);
  // 直播观看计时与播放器寿命解耦：按 roomId + 本次打开代次保存，换源/重载不归零。
  const [clockStore] = useState(() => new WatchClockStore());
  const [watchDiagnostics] = useState(
    () =>
      new WatchDiagnostics({
        sink: (event) => logUi("info", "watch.player", JSON.stringify(event)),
      }),
  );
  // 音量与弹幕开关按 roomId 索引（而非可复用的后端 slot 0..3），避免关房后新开房串房继承旧状态。
  const [volumes, setVolumes] = useState<Record<string, number>>({});
  const [loudHint, setLoudHint] = useState(true);
  const [danmaku, setDanmaku] = useState<Record<string, boolean>>({});
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);
  const notify = useNotify();
  const loadErrorShown = useRef(false);
  const [busy, setBusy] = useState(false);
  const { compact, setCompact, danmakuList, setDanmakuList, danmakuListMode, setDanmakuListMode, columnChat, setColumnChat } = useWatchPrefs();
  const chooseSinglePlacement = useCallback((placement: SingleDanmakuListMode) => {
    const next = selectSingleListPlacement(placement);
    setDanmakuListMode(next.mode);
    setDanmakuList(next.enabled);
  }, [setDanmakuListMode, setDanmakuList]);
  const listButton = useRef<HTMLButtonElement>(null);
  const [fullscreen, setFullscreen] = useState(false);
  const fullscreenRef = useRef(false);
  // 列表关闭的全屏模式下，右边缘唤出工具栏。
  const [hoverRail, setHoverRail] = useState(false);
  const hoverTimers = useRef<{ rail?: number }>({});
  const workspace = useRef<ReturnType<typeof createWorkspaceFullscreen> | null>(null);
  const immersiveRef = useRef(onImmersiveChange);
  immersiveRef.current = onImmersiveChange;

  // 分屏：树管版式与比例，order 管「第几格放哪个房间」。order 与后端 slot 解耦。
  const [tree, setTree] = useState<SplitNode>(() => buildTree(1));
  const [order, renderOrder] = useState<(string | null)[]>([]);
  const orderRef = useRef(order);
  const setOrder = useCallback((update: typeof order | ((current: typeof order) => typeof order)) => {
    const next = typeof update === "function" ? update(orderRef.current) : update;
    // 只在提交布局时清偏好。替换、重连期间的会话数可能短暂为零或两路。
    useWatchPrefs.getState().applyCellCount(next.length);
    orderRef.current = next;
    renderOrder(next);
  }, []);
  const clearRoomPrefs = useCallback((roomId: string) => {
    setVolumes((prev) => {
      if (!(roomId in prev)) return prev;
      const next = { ...prev };
      delete next[roomId];
      return next;
    });
    setDanmaku((prev) => {
      if (!(roomId in prev)) return prev;
      const next = { ...prev };
      delete next[roomId];
      return next;
    });
  }, []);

  const [panelOpen, setPanelOpen] = useState(false);
  const [layoutOpen, setLayoutOpen] = useState(false);
  const [addOpen, setAddOpen] = useState(false);
  // 首帧还不知道上次的布局，先别把空布局写回去覆盖它。
  // 浏览器预览没有 Tauri 运行时，不存在要恢复的布局，直接视为已启动。
  const [booted, setBooted] = useState(() => !isTauri());
  const [roomsLoaded, setRoomsLoaded] = useState(false);
  // 指针拖拽：不依赖 HTML5 DnD，WKWebView 里更可靠；拖拽中显示跟随指针的浮标。
  const [drag, setDrag] = useState<{ payload: DragPayload; x: number; y: number } | null>(null);
  const [drop, setDrop] = useState<DropZone | null>(null);
  const stageRef = useRef<SplitStageHandle | null>(null);
  const dragRef = useRef<{ payload: DragPayload } & DragTrack | null>(null);
  const dragCleanupRef = useRef<(() => void) | null>(null);
  const dropRef = useRef<DropZone | null>(null);
  // 悬停候选时浮出的「放到哪一格」选择器。
  const [picker, setPicker] = useState<{ roomId: string; x: number; y: number } | null>(null);
  const pickerRef = useRef(picker);
  pickerRef.current = picker;
  const pickerTrigger = useRef<HTMLButtonElement | null>(null);
  const pickerElementRef = useRef<HTMLDivElement | null>(null);
  const layoutOpenRef = useRef(layoutOpen);
  layoutOpenRef.current = layoutOpen;
  const layoutMenuRef = useRef<HTMLDivElement | null>(null);
  const panelOpenRef = useRef(panelOpen);
  panelOpenRef.current = panelOpen;
  const panelElementRef = useRef<HTMLDivElement | null>(null);
  const domFullscreenRef = useRef(false);
  const domFullscreenExitedAtRef = useRef<number | null>(null);
  const pickerTimer = useRef<number | undefined>(undefined);
  const [query, setQuery] = useState("");

  function showPlacement(roomId: string, row: Element) {
    window.clearTimeout(pickerTimer.current);
    const rect = row.getBoundingClientRect();
    setPicker({ roomId, x: rect.left, y: rect.top });
  }

  function hidePlacementSoon() {
    window.clearTimeout(pickerTimer.current);
    pickerTimer.current = window.setTimeout(() => {
      if (!pickerElementRef.current?.contains(document.activeElement)) setPicker(null);
    }, 160);
  }

  const seedRef = useRef(0);
  const seedPropRef = useRef(seed);
  seedPropRef.current = seed;
  const isSeedActive = useCallback(
    () => Boolean(seedPropRef.current) || seedRef.current !== 0,
    [],
  );
  const latestLayout = useRef("");
  // 存下来的布局解析不出来或启动 IPC 失败时不要再写回去，否则空布局会覆盖用户历史分屏。
  const persistOk = useRef(false);

  const [snapshots] = useState(createViewSnapshots);
  const load = useCallback(async () => {
    if (!mountedRef.current) return;
    const resolve = snapshots.begin();
    try {
      const [, nextSlots] = await Promise.all([roomSync.refresh(roomsList), viewSlots()]);
      if (!mountedRef.current) return;
      setRooms(roomSync.current);
      setSlots(resolve(nextSlots));
      setRoomsLoaded(true);
      loadErrorShown.current = false;
    } catch (err) {
      if (mountedRef.current && !loadErrorShown.current) {
        loadErrorShown.current = true;
        if (!isProxyError(err)) notify.error(err);
      }
    }
  }, [roomSync, notify, snapshots]);

  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    const listeners: (() => void)[] = [];
    let roomsTimer: number | undefined;
    const keepListener = async (registration: Promise<() => void>) => {
      try {
        const off = await registration;
        if (disposed) off();
        else listeners.push(off);
      } catch (err) {
        if (!disposed && !isProxyError(err)) notify.error(err);
      }
    };

    let reloadWhenVisible = false;
    const scheduleRoomsReload = () => {
      if (!windowActive()) {
        reloadWhenVisible = true;
        return;
      }
      if (disposed) return;
      // 集合级变化（添加/移除/导入）仍然整表重拉；单房间变化走下面的增量事件。
      if (roomsTimer !== undefined) window.clearTimeout(roomsTimer);
      roomsTimer = window.setTimeout(() => {
        roomsTimer = undefined;
        if (!windowActive()) {
          reloadWhenVisible = true;
          return;
        }
        void roomSync.refresh(roomsList)
          .then(() => { if (!disposed) setRooms(roomSync.current); })
          .catch(() => undefined);
      }, 200);
    };
    const syncActivity = () => {
      const active = windowActive();
      roomSync.setPaused(!active, setRooms);
      if (active && reloadWhenVisible) {
        reloadWhenVisible = false;
        scheduleRoomsReload();
      }
    };
    const stopActivity = subscribeActivity(syncActivity);
    syncActivity();
    void keepListener(onRoomsChanged(scheduleRoomsReload));
    const roomReady = keepListener(onRoomChanged((view) => {
      if (disposed) return;
      if (!roomSync.enqueue(view, setRooms)) {
        scheduleRoomsReload();
      }
    }));

    // 先订阅 onViewChanged，订阅生效后才拉取初始快照；期间若收到视图事件会重新拉取，
    // 且 seed 激活时快照绝不覆写 slots/布局。
    const mount = startWatchMountSync<RoomView>({
      subscribeViews: onViewChanged,
      fetchSnapshot: async () => {
        // 先等上一次「离开观看页」的挂起跑完，避免读到还没清掉的旧槽位。
        await Promise.all([whenViewsIdle(), whenWatchLayoutSaved(), roomReady]);
        const [rawLayout, rooms, slots] = await Promise.all([
          layoutGet(), roomSync.refresh(roomsList), viewSlots(),
        ]);
        return { rawLayout, rooms, slots };
      },
      isSeedActive,
      onViewEvent: (next) => {
        if (disposed) return;
        snapshots.event(next);
        setSlots(next);
      },
      onReady: async ({ rawLayout: raw, slots: nextSlots }, meta) => {
        if (disposed) return;
        setRooms(roomSync.current);
        setRoomsLoaded(true);
        if (meta.seedActive || isSeedActive()) {
          // 监控指定的布局已由 applySeed 应用，启动快照不能覆盖它。
          persistOk.current = true;
          setBooted(true);
          return;
        }
        const savedLayout = parseLayout(raw);
        // 快照拉取期间有更新的视图事件时，不能再用旧 slots 覆盖当前状态；
        // 但布局初始化仍应使用最新事件 slots，避免跳过 order/tree/restore。
        const resolve = snapshots.begin();
        const initialSlots = meta.slotsFresh ? nextSlots : (meta.latestEventSlots ?? nextSlots);
        let canPersist = true;
        if (raw && !savedLayout) canPersist = false;
        await runViewTransition(async () => {
          if (disposed) return;
          if (isSeedActive()) {
            canPersist = true;
            return;
          }
          const effectiveSlots = resolve(initialSlots);
          setSlots(effectiveSlots);
          if (effectiveSlots.length > 0) {
            // 已有会话（例如开发时热更新）：以会话为准，只套用同路数的版式。
            const ids = [...effectiveSlots].sort((a, b) => a.slot - b.slot).map((session) => session.roomId);
            if (savedLayout && savedLayout.count === ids.length) setTree(savedLayout.tree);
            setOrder(ids);
          } else if (savedLayout && savedLayout.rooms.some(Boolean)) {
            // 上次离开时的布局：先摆好格子（离线房间保留占位），再逐路拉起。
            setOrder(savedLayout.rooms);
            setTree(savedLayout.tree);
            if (!disposed && !isSeedActive()) await restore(savedLayout.rooms);
          }
        });
        if (disposed) return;
        persistOk.current = canPersist;
        setBooted(true);
      },
      onError: (stage, err) => {
        if (!disposed) {
          console.warn(`watch mount ${stage} unavailable`, err);
          if (!isProxyError(err)) notify.error(err);
        }
      },
    });
    void mount.ready.catch((err) => {
      if (disposed) return;
      if (!isProxyError(err)) notify.error(err);
      // 启动同步失败时保持禁止持久化，避免 500ms 防抖把空布局写库覆盖历史分屏。
      persistOk.current = false;
      setBooted(true);
    });

    return () => {
      disposed = true;
      if (roomsTimer !== undefined) window.clearTimeout(roomsTimer);
      stopActivity();
      roomSync.dispose();
      mount.dispose();
      for (const off of listeners) off();
    };
    // 只在挂载时跑一次；seed 变化由下面的 effect 处理
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const sessions = useMemo(() => [...slots].sort((a, b) => a.slot - b.slot), [slots]);

  const watchedIds = useMemo(() => new Set(sessions.map((session) => session.roomId)), [sessions]);
  const roomById = useMemo(() => {
    const map = new Map<string, RoomView>();
    for (const view of rooms) map.set(view.room.id, view);
    return map;
  }, [rooms]);

  // 版面格数由 order 决定，不再跟着后端会话数跳：替换房间时 count 不会短暂掉一格，
  // 也就不会触发「版式被重置」的莫名状态。
  const count = order.length;
  const chatRooms = visibleChatRooms(order, watchedIds, id => roomById.get(id)?.room.platform);
  const hasChat = chatRooms.size > 0;
  const single = hasChat && canShowDanmakuList(order, sessions);
  const showList = single && danmakuList;
  const listInside = showList && danmakuListMode === "inside";
  const showRightList = showList && !listInside;
  const effectiveTree = leafCount(tree) === count ? tree : chatLayoutTree(count, columnChat);
  const columnsAvailable = hasChat && count >= 2 && isColumnLayout(effectiveTree);
  const columns = columnsAvailable && columnChat;
  const columnAction = t(!columnsAvailable ? "watch.columnChat.unavailable" :
    columns ? "watch.columnChat.close" : "watch.columnChat.open");
  const floatingRail = fullscreen && !showList && !columns;
  const rightListAction = t(showRightList ? "watch.danmakuList.collapse" : "watch.danmakuList.open");
  const insideListAction = t(listInside ? "watch.danmakuList.insideClose" : "watch.danmakuList.inside");
  const chatKey = chatLayoutKey({
    columns,
    count,
    variant: layoutVariant(effectiveTree),
    singleList: showList,
    listInside,
  });
  const toggleSingleListAt = (action: SingleDanmakuListMode) => {
    setPanelOpen(false);
    const next = toggleSingleList({ enabled: Boolean(showList), mode: danmakuListMode }, action);
    setDanmakuListMode(next.mode);
    setDanmakuList(next.enabled);
  };

  // 版式树的叶子数必须与格数一致；只在真正增删格子时重建。
  useEffect(() => {
    if (count === 0) return;
    if (leafCount(tree) !== count) setTree(chatLayoutTree(count, columnChat));
    else if (count > 1 && columnChat && !isColumnLayout(tree)) setColumnChat(false);
  }, [count, tree, columnChat, setColumnChat]);

  // 计时跟随 order 中的房间（含重连占位），而不是短暂的 slots/url：
  // 用户关房、替换或移除才结束旧计时；交换位置、换源、重连占位都保留原房间代次。
  useEffect(() => {
    const openRoomIds = order.filter((id): id is string => Boolean(id));
    clockStore.syncRooms(openRoomIds);
    watchDiagnostics.retainReloadIntents(openRoomIds);
  }, [clockStore, order, watchDiagnostics]);
  // 离开观看页（卸载整页）结束所有房间计时，返回后即使恢复同一布局也从零开始。
  useEffect(() => () => clockStore.closeAll(), [clockStore]);

  useEffect(() => {
    if (!isTauri() || !booted || !persistOk.current) return;
    const payload = serializeLayout(count, tree, order);
    latestLayout.current = payload;
    const timer = window.setTimeout(() => {
      void saveWatchLayout(payload);
    }, 500);
    return () => window.clearTimeout(timer);
  }, [tree, order, count, booted]);

  // 房间被移除后，格子里的 id 也要跟着消失，避免留下点不掉的占位。
  useEffect(() => {
    if (!booted || !roomsLoaded) return;
    const alive = roomById;
    const removedIds = orderRef.current.filter(
      (id): id is string => typeof id === "string" && !alive.has(id),
    );
    if (removedIds.length === 0) return;
    setOrder((prev) => {
      if (!prev.some((id) => id && !alive.has(id))) return prev;
      return prev.filter((id) => id && alive.has(id));
    });
    // 只在它已不在任何剩余槽位时清掉旧音量/弹幕状态，避免误清仍在别处的房间。
    for (const roomId of removedIds) {
      if (!orderRef.current.includes(roomId)) clearRoomPrefs(roomId);
    }
  }, [roomById, booted, roomsLoaded, clearRoomPrefs]);

  // 切 Tab 会卸载本页，防抖还没到点就先把布局落库。
  useEffect(() => {
    return () => {
      if (isTauri() && persistOk.current && latestLayout.current) {
        void saveWatchLayout(latestLayout.current);
      }
    };
  }, []);

  useEffect(() => {
    if (!seed) return;
    seedRef.current = seed.nonce;
    let disposed = false;
    void applySeed(seed.ids, seed.kind, () => disposed).finally(() => {
      if (!disposed) onSeedApplied?.(seed.nonce);
    });
    return () => { disposed = true; };
    // applySeed 用最新 tabs，不需要进依赖
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [seed]);

  const sounding = sessions.filter((session) => (volumes[session.roomId] ?? 0) > 0).length;
  useEffect(() => {
    if (sounding < 3) setLoudHint(true);
  }, [sounding]);

  const setVolume = (roomId: string, volume: number) =>
    setVolumes((prev) => ({ ...prev, [roomId]: volume }));
  const toggleDanmaku = (roomId: string) =>
    setDanmaku((prev) => ({ ...prev, [roomId]: !(prev[roomId] ?? true) }));

  // 多路同时发声只提醒一次；音量由各播放器自己调，不再提供全局静音。
  useEffect(() => {
    if (sounding < 3 || !loudHint) return;
    setLoudHint(false);
    notify.toast({ type: "warning", title: t("watch.multiSound") });
  }, [loudHint, notify, sounding, t]);

  /** 版式 kind → 分割树；路数对不上时退回该路数的默认版式。 */
  function treeFor(kind: LayoutKind | undefined, n: number) {
    const candidate =
      kind === "single"
        ? buildTree(1)
        : kind === "row"
          ? buildTree(2)
          : kind === "col"
            ? buildTree(2, "alt")
            : kind === "top"
              ? buildTree(3)
              : kind === "left"
                ? buildTree(3, "alt")
                : kind === "quad"
                  ? buildTree(4)
                  : kind === "portrait"
                    ? portraitTree(n)
                    : buildTree(n);
    return leafCount(candidate) === n ? candidate : buildTree(n);
  }

  /** 从监控页多选进入：先摆好格子与版式，再按差异复用/新开槽位，不整页重建。 */
  async function applySeed(ids: string[], kind: LayoutKind | undefined, disposed: () => boolean) {
    const wanted = ids.slice(0, MAX_SLOTS);
    const previousRooms = orderRef.current.filter((id): id is string => Boolean(id));
    const layout = treeFor(kind, wanted.length);
    setOrder(wanted);
    setTree(layout);
    // seed 覆盖布局后，被挤出槽位的旧房间不再保留音量/弹幕状态。
    for (const oldRoomId of previousRooms) {
      if (!orderRef.current.includes(oldRoomId)) clearRoomPrefs(oldRoomId);
    }
    if (isTauri()) {
      persistOk.current = true;
      latestLayout.current = serializeLayout(wanted.length, layout, wanted);
      void saveWatchLayout(latestLayout.current);
    }
    setBusy(true);
    try {
      await runViewTransition(async () => {
        if (disposed()) return;
        const current = await viewSlots();
        if (disposed()) return;
        const wantedSet = new Set(wanted);
        await Promise.all(
          current
            .filter((session) => !wantedSet.has(session.roomId))
            .map((session) => viewClose(session.slot).catch(() => undefined)),
        );
        if (disposed()) return;
        const opened = new Set(current.map((session) => session.roomId));
        await Promise.all(wanted.filter((id) => !opened.has(id)).map((id) =>
          viewOpen(id).catch(() => undefined),
        ));
      });
      if (disposed()) return;
      setPanelOpen(false);
      await load();
    } catch (err) {
      if (!disposed() && !isProxyError(err)) notify.error(err);
    } finally {
      if (!disposed()) setBusy(false);
    }
  }

  /** 回到观看页：按上次布局逐路恢复；离线/失败的路保留占位，不改变格子数量。 */
  async function restore(roomsToOpen: (string | null)[]) {
    const ids = roomsToOpen.filter((id): id is string => Boolean(id));
    await Promise.all(
      ids.map(async (id) => {
        try {
          await viewOpen(id);
        } catch {
          // 保留占位
        }
      }),
    );
    // 恢复途中若 seed 已激活，后续 load 不能覆盖 applySeed 的会话。
    if (isSeedActive()) return;
    await load();
  }

  async function watchRoom(roomId: string, replaceAt?: number) {
    if (!mountedRef.current) return;
    // 选完候选后放置器要立刻收掉：候选行随即从列表里消失，pointerleave 不会再来。
    window.clearTimeout(pickerTimer.current);
    setPicker(null);
    const previous = replaceAt === undefined ? undefined : orderRef.current[replaceAt];
    setBusy(true);
    try {
      await runViewTransition(async () => {
        if (!mountedRef.current) return;
        const current = orderRef.current;
        const target = replaceAt === undefined ? -1 : previous ? current.indexOf(previous) : replaceAt;
        if (replaceAt !== undefined && (target < 0 || current[target] !== previous)) return;
        if (previous === roomId) return;
        const existing = current.indexOf(roomId);
        if (existing >= 0) {
          if (replaceAt !== undefined) swapCells(target, existing);
          return;
        }
        if (replaceAt === undefined && current.length >= MAX_SLOTS) {
          notify.warning(t("watch.slotsFull"));
          return;
        }
        const session = previous ? (await viewSlots()).find((item) => item.roomId === previous) : undefined;
        if (!mountedRef.current) return;
        if (session) await viewReplace(session.slot, roomId);
        else await viewOpen(roomId);
        if (!mountedRef.current) return;
        setOrder((latest) => applyRoomOpen(latest, roomId, previous, target));
        if (previous && previous !== roomId && !orderRef.current.includes(previous)) {
          clearRoomPrefs(previous);
        }
        setPanelOpen(false);
        await load();
      });
    } catch (err) {
      if (mountedRef.current && !isProxyError(err)) notify.error(err);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  }

  /** 添加弹窗成功后：房间在播就直接开一格，离线则只刷新列表。 */
  async function handleRoomAdded(view: RoomView) {
    await load();
    if (mountedRef.current && view.room.isLive) await watchRoom(view.room.id);
  }

  async function closeSlot(slot: number) {
    const roomId = sessions.find((session) => session.slot === slot)?.roomId;
    if (!roomId) return;
    try {
      await runViewTransition(async () => {
        const session = (await viewSlots()).find((item) => item.roomId === roomId);
        if (session) await viewClose(session.slot);
        setOrder((latest) => latest.filter((id) => id !== roomId));
        if (!orderRef.current.includes(roomId)) clearRoomPrefs(roomId);
        await load();
      });
    } catch (err) {
      if (!isProxyError(err)) notify.error(err);
    }
  }

  async function changeQuality(slot: number, qn: number) {
    const current = sessions.find((session) => session.slot === slot);
    const roomId = current?.roomId;
    const pending = Boolean(roomId && current.requestedQn !== qn);
    if (pending && roomId) watchDiagnostics.noteReloadIntent(roomId, "quality-change");
    try {
      await viewSetQuality(slot, qn);
    } catch (err) {
      if (pending && roomId) watchDiagnostics.clearReloadIntent(roomId);
      if (!isProxyError(err)) notify.error(err);
    }
  }

  async function changeLine(slot: number, line: string | null) {
    const current = sessions.find((session) => session.slot === slot);
    const roomId = current?.roomId;
    const pending = Boolean(roomId && current.preferredLine !== line);
    if (pending && roomId) watchDiagnostics.noteReloadIntent(roomId, "line-change");
    try {
      await viewSetLine(slot, line);
    } catch (err) {
      if (pending && roomId) watchDiagnostics.clearReloadIntent(roomId);
      if (!isProxyError(err)) notify.error(err);
    }
  }

  async function retrySlot(slot: number): Promise<boolean> {
    const roomId = sessions.find((session) => session.slot === slot)?.roomId;
    if (roomId) watchDiagnostics.noteReloadIntent(roomId, "manual-retry");
    try {
      await viewRetry(slot);
      return true;
    } catch (err) {
      if (roomId) watchDiagnostics.clearReloadIntent(roomId);
      if (!isProxyError(err)) notify.error(err);
      return false;
    }
  }

  /** 占位格重试：纳入 runViewTransition 串行队列，避免与移除/切页并发泄漏隐藏后端槽位。 */
  async function openPlaceholder(roomId: string) {
    setBusy(true);
    try {
      await runViewTransition(async () => {
        if (!mountedRef.current || !orderRef.current.includes(roomId)) return;
        await viewOpen(roomId);
        if (!mountedRef.current || !orderRef.current.includes(roomId)) {
          const opened = (await viewSlots()).find((item) => item.roomId === roomId);
          if (opened) await viewClose(opened.slot).catch(() => undefined);
          return;
        }
        await load();
      });
    } catch (err) {
      if (mountedRef.current && !isProxyError(err)) notify.error(err);
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  }

  /** 占位格移除：立即移除格子并在事务内清理任何刚被并发打开的后端槽位。 */
  async function removePlaceholder(roomId: string) {
    setOrder((prev) => prev.filter((id) => id !== roomId));
    if (!orderRef.current.includes(roomId)) clearRoomPrefs(roomId);
    try {
      await runViewTransition(async () => {
        const opened = (await viewSlots()).find((item) => item.roomId === roomId);
        if (opened) {
          await viewClose(opened.slot);
          if (mountedRef.current) await load();
        }
      });
    } catch (err) {
      if (mountedRef.current && !isProxyError(err)) notify.error(err);
    }
  }

  const swapCells = (from: number, to: number) => {
    setOrder((prev) => {
      if (
        from === to ||
        !Number.isInteger(from) ||
        !Number.isInteger(to) ||
        from < 0 ||
        to < 0 ||
        from >= prev.length ||
        to >= prev.length
      ) {
        return prev;
      }
      const next = [...prev];
      const a = next[from];
      next[from] = next[to];
      next[to] = a;
      return next;
    });
  };

  const applyLayout = (kind: LayoutVariant) => {
    setTree(kind === "portrait" ? portraitTree(count) : buildTree(count, kind));
  };

  /** 拖到哪一格就和哪一格交换：语义固定为「换房间」，与位置前后无关，任何落点都会变化。 */
  const swapRef = useRef(swapCells);
  swapRef.current = swapCells;

  // 监听器在 pointerdown 里同步挂上，不依赖下一次 render，快速拖拽也不会丢事件。
  useEffect(() => () => {
    dragCleanupRef.current?.();
    window.clearTimeout(pickerTimer.current);
    for (const timer of Object.values(hoverTimers.current)) window.clearTimeout(timer);
  }, []);

  const startDrag = (payload: DragPayload, event: ReactPointerEvent) => {
    if (event.button !== 0) return;
    event.preventDefault();
    event.stopPropagation();
    // 上一次拖拽若没收尾（指针在窗口外松开），先清掉旧监听，避免下一次拖拽被它吞掉。
    dragCleanupRef.current?.();
    // 把指针捕获在抓手上：即使中途重排/重渲染，pointermove/up 也不会丢。
    try {
      event.currentTarget.setPointerCapture?.(event.pointerId);
    } catch {
      // 合成事件没有真实 pointerId，捕获会抛错；window 上的监听已经足够收尾。
    }
    dragRef.current = { payload, ...beginDragTrack(event.clientX, event.clientY) };
    dropRef.current = null;
    setDrag({ payload, x: event.clientX, y: event.clientY });
    setDrop(null);

    const move = (moveEvent: PointerEvent) => {
      const current = dragRef.current;
      if (!current) return;
      const next = moveDragTrack(current, moveEvent.clientX, moveEvent.clientY);
      current.x = next.x;
      current.y = next.y;
      current.moved = next.moved;
      setDrag({ payload: current.payload, x: moveEvent.clientX, y: moveEvent.clientY });
      const hit = stageRef.current?.hitTest(moveEvent.clientX, moveEvent.clientY) ?? null;
      // 拖回自己身上不画落点，避免「看起来能放，松手却没变化」。
      const zone = hit && hit.index !== current.payload.index ? hit : null;
      dropRef.current = zone;
      setDrop(zone);
    };
    const cleanup = () => {
      removeListeners();
      dragCleanupRef.current = null;
    };
    const finish = (commit: boolean) => {
      cleanup();
      const current = dragRef.current;
      dragRef.current = null;
      const zone = dropRef.current;
      dropRef.current = null;
      if (current && commit) {
        const target = resolveDragSwap(current.payload.index, zone?.index ?? null, current.moved);
        if (target !== null) swapRef.current(current.payload.index, target);
      }
      setDrag(null);
      setDrop(null);
    };
    const removeListeners = listenForDrag(window, move, finish);
    dragCleanupRef.current = cleanup;
  };

  useEffect(() => {
    if (panelOpen) return;
    window.clearTimeout(pickerTimer.current);
    setPicker(null);
  }, [panelOpen]);

  // 路数掉回 1 时隐藏布局菜单，避免下次开多路时凭空弹出来。
  useEffect(() => {
    if (count < 2) setLayoutOpen(false);
  }, [count]);

  // 打开候选面板时收起布局菜单，两个浮层不叠在一起。
  useEffect(() => {
    if (panelOpen) setLayoutOpen(false);
  }, [panelOpen]);

  const hoverRailChrome = useCallback((on: boolean) => {
    const timer = hoverTimers.current.rail;
    if (timer) window.clearTimeout(timer);
    if (on) {
      setHoverRail(true);
      return;
    }
    hoverTimers.current.rail = window.setTimeout(() => setHoverRail(false), 140);
  }, []);

  const toggleFullscreen = useCallback(() => {
    void workspace.current?.toggle();
  }, []);

  // 直播播放器、右栏、F11 与系统窗口共用同一个全屏状态，浮层仍可挂载在 body。
  useEffect(() => {
    if (!isTauri()) return;
    const win = getCurrentWindow();
    const controller = createWorkspaceFullscreen(win, (next) => {
      fullscreenRef.current = next;
      setFullscreen(next);
      if (!next) setHoverRail(false);
      immersiveRef.current?.(next);
    }, notify.error);
    workspace.current = controller;
    const unlisten = win.onResized(controller.sync);
    void controller.sync();
    return () => {
      workspace.current = null;
      controller.dispose();
      void unlisten.then((off) => off()).catch(() => undefined);
      if (fullscreenRef.current) immersiveRef.current?.(false);
    };
  }, [notify]);

  // 兼容 WebView 自己进入的 DOM 全屏，避免同一次 Escape 同时退出窗口全屏。
  useEffect(() => {
    const sync = () => {
      const next = Boolean(documentFullscreenElement());
      const was = domFullscreenRef.current;
      domFullscreenRef.current = next;
      if (was && !next) {
        // 浏览器原生退出单格 DOM 全屏会先发 fullscreenchange，再发 Escape keydown；
        // 记录退出时刻供本次 Escape 消费，避免同一次按键同时退出窗口全屏。
        domFullscreenExitedAtRef.current = performance.now();
      } else if (next) {
        domFullscreenExitedAtRef.current = null;
      }
    };
    document.addEventListener("fullscreenchange", sync);
    document.addEventListener("webkitfullscreenchange", sync);
    sync();
    return () => {
      document.removeEventListener("fullscreenchange", sync);
      document.removeEventListener("webkitfullscreenchange", sync);
    };
  }, []);

  // Esc 优先关闭打开的布局浮层/候选抽屉/放置器，再逐级退出 DOM 全屏与窗口全屏；输入框里不抢键。
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.isComposing) return;
      if (event.key === "Escape") {
        if (layoutOpenRef.current && !layerHandlesKey(event, layoutMenuRef.current)) {
          event.preventDefault();
          event.stopPropagation();
          setLayoutOpen(false);
          return;
        }
        if (pickerRef.current && pickerElementRef.current && !layerHandlesKey(event, pickerElementRef.current, panelElementRef.current)) {
          event.preventDefault();
          event.stopPropagation();
          window.clearTimeout(pickerTimer.current);
          if (pickerElementRef.current?.contains(document.activeElement)) {
            pickerTrigger.current?.focus({ preventScroll: true });
          }
          setPicker(null);
          return;
        }
        if (panelOpenRef.current && !layerHandlesKey(event, panelElementRef.current)) {
          event.preventDefault();
          event.stopPropagation();
          setPanelOpen(false);
          return;
        }
      }
      if (layerHandlesKey(event)) return;
      const target = event.target as HTMLElement | null;
      if (target && (target.tagName === "INPUT" || target.tagName === "TEXTAREA")) return;
      if (event.key === "Escape") {
        const active = document.activeElement?.closest("[data-watch-cell]");
        const close = active?.querySelector<HTMLButtonElement>("[data-column-close]") ??
          document.querySelector<HTMLButtonElement>("[data-column-close]");
        if (close) {
          event.preventDefault();
          if (!event.repeat) close.click();
          return;
        }
        const exitedAt = domFullscreenExitedAtRef.current;
        const domRecentlyExited =
          exitedAt !== null && performance.now() - exitedAt <= DOM_FULLSCREEN_EXIT_GRACE_MS;
        const action = resolveFullscreenEscapeAction(
          Boolean(documentFullscreenElement()) || domFullscreenRef.current,
          fullscreenRef.current,
          domRecentlyExited,
        );
        if (action === "exit-dom") {
          event.preventDefault();
          event.stopPropagation();
          void exitDocumentFullscreen().catch(() => undefined);
          return;
        }
        if (action === "consume") {
          event.preventDefault();
          event.stopPropagation();
          domFullscreenExitedAtRef.current = null;
          return;
        }
        if (action === "exit-window") {
          event.preventDefault();
          if (!event.repeat) toggleFullscreen();
          return;
        }
      }
      if (event.key === "F11") {
        event.preventDefault();
        if (!event.repeat) toggleFullscreen();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [toggleFullscreen]);

  const candidates = useMemo(
    () => rooms.filter((view) => view.room.isLive && !watchedIds.has(view.room.id)),
    [rooms, watchedIds],
  );
  const filtered = useMemo(() => {
    const needle = query.trim().toLowerCase();
    if (!needle) return candidates;
    return candidates.filter(view =>
      confirmedRoomTitle(view).toLowerCase().includes(needle) ||
      (view.room.hostName ?? "").toLowerCase().includes(needle),
    );
  }, [candidates, query]);

  const layoutOptions: Array<{ kind: LayoutVariant; label: string; glyph: LayoutKind }> =
    count === 4
      ? [
          { kind: "default", label: t("watch.layout.quad"), glyph: "quad" },
          { kind: "portrait", label: t("watch.layout.portrait"), glyph: "portrait" },
        ]
      : count === 3
        ? [
            { kind: "default", label: t("watch.layout.threeBig"), glyph: "top" },
            { kind: "alt", label: t("watch.layout.threeCol"), glyph: "left" },
            { kind: "portrait", label: t("watch.layout.portrait"), glyph: "portrait" },
          ]
        : [
            { kind: "default", label: t("watch.layout.twoH"), glyph: "row" },
            { kind: "alt", label: t("watch.layout.twoV"), glyph: "col" },
          ];

  const variant = layoutVariant(tree);
  const currentLayout = layoutOptions.find((option) => option.kind === variant) ?? layoutOptions[0];

  // 布局恢复前，初始的空列表还不能代表实际观看状态。
  if (!booted) return loadingFallback;

  return (
    <div className="relative flex h-full min-h-0 min-w-0 overflow-hidden bg-canvas text-ink">
      <PageShell className="relative min-w-0">
        <div className="relative min-h-0 flex-1">
          {count === 0 ? (
            <div className="h-full overflow-auto bg-canvas">
              <div className="mx-auto flex min-h-full w-full max-w-[920px] flex-col justify-center px-6 py-8">
                <section className="grid overflow-hidden rounded-hero border border-line bg-surface shadow-[var(--shadow-panel-soft)] md:grid-cols-[minmax(0,1fr)_320px]">
                  <div className="flex min-h-[280px] min-w-0 flex-col items-center justify-center px-7 py-8 text-center">
                    <span className="text-muted">
                      <EmptyArt kind="watch" size={44} />
                    </span>
                    <h2 className="mt-4 text-heading font-semibold tracking-[-0.01em] text-ink">
                      {t("watch.emptyTitle")}
                    </h2>
                    <p className="mt-1.5 max-w-[300px] text-caption leading-5 text-muted">
                      {t("watch.emptyBody")}
                    </p>
                    <div className="mt-4">
                      <Button size="md" variant="primary" onClick={() => setAddOpen(true)}>
                        {t("watch.panel.addLabel")}
                      </Button>
                    </div>
                  </div>

                  <div className="flex h-[280px] min-w-0 flex-col border-t border-line md:border-l md:border-t-0">
                    <div className="flex shrink-0 items-center justify-between gap-2 border-b border-line px-4 py-3">
                      <h3 className="text-body font-semibold text-ink">{t("watch.emptyLiveTitle")}</h3>
                      {candidates.length > 4 ? (
                        <button
                          type="button"
                          onClick={() => setPanelOpen(true)}
                          className="focus-ring rounded-badge px-1 py-0.5 text-meta text-accent-text transition-colors hover:bg-accent-soft"
                        >
                          {t("watch.emptyViewAll")}
                        </button>
                      ) : null}
                    </div>

                    {candidates.length === 0 ? (
                      <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-2 px-6 text-center">
                        <span className="flex h-8 w-8 items-center justify-center rounded-full bg-raised text-faint">
                          <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
                            <rect x="2.2" y="3.2" width="11.6" height="9.6" rx="1.6" />
                            <path d="M2.2 6.2h11.6M5.4 3.2v2.2M10.6 3.2v2.2" strokeLinecap="round" />
                          </svg>
                        </span>
                        <p className="text-caption leading-4 text-faint">{t("watch.emptyNoLive")}</p>
                      </div>
                    ) : (
                      <ScrollArea className="min-h-0 flex-1" orientation="vertical" fade={16} label={t("watch.emptyLiveTitle")} viewportClassName="p-2">
                        <VirtualRows items={candidates} getKey={byRoom} estimate={52} renderRow={view => (
                            <button
                              key={view.room.id}
                              type="button"
                              onClick={() => void watchRoom(view.room.id)}
                              title={displayRoomTitle(view, t("monitor.titleMissing"), view.room.hostName)}
                              className="focus-ring group flex w-full items-center gap-2.5 rounded-card px-2 py-2 text-left transition-colors hover:bg-raised"
                            >
                              <RemoteAvatar
                                platform={view.room.platform}
                                url={view.room.avatarUrl}
                                className="h-7 w-7 shrink-0 rounded-full bg-raised object-cover ring-1 ring-line"
                                fallback={
                                  <span className="flex h-7 w-7 shrink-0 items-center justify-center rounded-full bg-raised text-meta font-medium text-muted">
                                    {(view.room.hostName || confirmedRoomTitle(view) || "?").slice(0, 1).toUpperCase()}
                                  </span>
                                }
                              />
                              <span className="min-w-0 flex-1">
                                <span className="block truncate text-caption font-medium text-ink">
                                  {displayRoomTitle(view, t("monitor.titleMissing"), view.room.hostName)}
                                </span>
                                <span className="mt-0.5 block truncate text-meta text-faint">
                                  {view.room.hostName}
                                </span>
                              </span>
                              <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" className="shrink-0 text-faint opacity-60 transition-opacity group-hover:opacity-100" aria-hidden>
                                <path d="m6 3 5 5-5 5" strokeLinecap="round" strokeLinejoin="round" />
                              </svg>
                            </button>
                        )} />
                      </ScrollArea>
                    )}
                  </div>
                </section>
              </div>
            </div>
          ) : (
            <SplitStage
              ref={stageRef}
              tree={effectiveTree}
              count={count}
              drop={drop}
              compact={compact}
              onTreeChange={(next) => setTree(next)}
              cellKey={(index) => order[index] ?? `empty-${index}`}
              renderCell={(index, rect) => {
                const roomId = order[index] ?? null;
                const session = roomId ? sessions.find((item) => item.roomId === roomId) : undefined;
                const view = roomId ? roomById.get(roomId) : undefined;
                if (!session) {
                  const room = view?.room;
                  const fallback = view ? view.room.hostName || view.room.roomKey : "";
                  return (
                    <div className="flex h-full flex-col items-center justify-center gap-1.5 rounded-card border border-dashed border-line bg-surface/60 px-4 text-center">
                      <span className="max-w-full truncate text-body font-medium text-ink-soft">
                        {view
                          ? view.room.hostName || displayRoomTitle(view, t("monitor.titleMissing"), fallback)
                          : t("watch.stage.empty")}
                      </span>
                      {room ? (
                        <span className="text-meta text-faint">
                          {room.isLive ? t("watch.stage.starting") : t("watch.stage.offline")}
                        </span>
                      ) : null}
                      {roomId ? (
                        <div className="mt-1 flex items-center gap-1.5">
                          {room ? (
                            <Button size="sm" variant="secondary" onClick={() => void openPlaceholder(room.id)}>
                              {t("watch.retry")}
                            </Button>
                          ) : null}
                          <Button
                            size="sm"
                            variant="ghost"
                            onClick={() => void removePlaceholder(roomId)}
                          >
                            {t("watch.remove")}
                          </Button>
                        </div>
                      ) : null}
                    </div>
                  );
                }
                return (
                  <SlotCell
                    key={JSON.stringify([session.roomId, session.viewGeneration])}
                    session={session}
                    room={view?.room}
                    titleMissing={view ? isLiveTitleMissing(view) : false}
                    count={count}
                    compact={compact}
                    volume={volumes[session.roomId] ?? 0}
                    danmaku={danmaku[session.roomId] ?? true}
                    columns={columns && chatRooms.has(session.roomId)}
                    cellWidth={rect.width}
                    cellHeight={rect.height}
                    showList={showList}
                    listInside={listInside}
                    chatLayoutKey={chatKey}
                    onSinglePlacement={chooseSinglePlacement}
                    fullscreen={fullscreen}
                    onFullscreen={toggleFullscreen}
                    onCloseList={() => {
                      setDanmakuList(false);
                      if (!documentFullscreenElement()) listButton.current?.focus({ preventScroll: true });
                    }}
                    onVolume={(value) => setVolume(session.roomId, value)}
                    onToggleDanmaku={() => toggleDanmaku(session.roomId)}
                    onQuality={(qn) => void changeQuality(session.slot, qn)}
                    onLine={(line) => void changeLine(session.slot, line)}
                    onClose={() => void closeSlot(session.slot)}
                    onRetry={() => retrySlot(session.slot)}
                    onDragStart={(event) => startDrag({ kind: "cell", index }, event)}
                    clockStore={clockStore}
                    diagnostics={watchDiagnostics}
                  />
                );
              }}
            />
          )}

          {panelOpen ? (
            <div
              ref={panelElementRef}
              role="dialog"
              aria-modal="true"
              aria-label={t("watch.panel.title")}
              className={cx(
                "animate-sheet absolute inset-y-0 z-30 flex w-[320px] flex-col border-l border-line bg-surface shadow-pop",
                floatingRail ? "right-12" : "right-0",
              )}
            >
              <header className="flex shrink-0 items-start justify-between gap-3 border-b border-line px-4 py-3.5">
                <div className="min-w-0">
                  <h2 className="text-strong font-semibold text-ink">{t("watch.panel.title")}</h2>
                  <p className="mt-0.5 text-caption leading-4 text-faint">{t("watch.panel.subtitle")}</p>
                </div>
                <button
                  type="button"
                  onClick={() => setPanelOpen(false)}
                  aria-label={t("watch.closePanel")}
                  className="focus-ring -mr-1 flex h-7 w-7 shrink-0 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink-soft"
                >
                  <svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden>
                    <path d="M2.5 2.5 9.5 9.5M9.5 2.5 2.5 9.5" strokeLinecap="round" />
                  </svg>
                </button>
              </header>

              <div className="shrink-0 px-3 pt-3">
                <SearchField
                  label={t("watch.panel.search")}
                  hideLabel
                  value={query}
                  onValueChange={(text) => {
                    setPicker(null);
                    setQuery(text);
                  }}
                  placeholder={t("watch.panel.search")}
                  clearLabel={t("common.clear")}
                  spellCheck={false}
                  rootClassName="w-full"
                />
              </div>
              <p className="shrink-0 px-3 pb-2 pt-1.5 text-meta leading-4 text-faint">
                {t("watch.panel.dragHint")}
              </p>

              <div className="flex shrink-0 items-center justify-between px-3 pb-1.5">
                <span className="text-meta font-medium uppercase tracking-[0.08em] text-faint">
                  {t("watch.panel.available")}
                </span>
              </div>

              {filtered.length === 0 ? (
                <div className="flex min-h-0 flex-1 items-center justify-center">
                  <InlineEmpty icon="watch" title={t("watch.panel.empty")} className="py-4" />
                </div>
              ) : (
                <ScrollArea className="min-h-0 flex-1" orientation="vertical" fade={16} label={t("watch.panel.available")}
                  viewportClassName="px-2 pb-2" onScroll={() => setPicker(null)}>
                  <VirtualRows items={filtered} getKey={byRoom} estimate={52} filterKey={query} renderRow={view => (
                      <div
                        key={view.room.id}
                        onPointerEnter={(event) => showPlacement(view.room.id, event.currentTarget)}
                        onPointerLeave={hidePlacementSoon}
                        className="group flex items-center rounded-card hover:bg-raised"
                      >
                        <button
                          type="button"
                          disabled={busy}
                          onClick={() => void watchRoom(view.room.id)}
                          title={displayRoomTitle(view, t("monitor.titleMissing"), view.room.hostName)}
                          className="focus-ring flex min-w-0 flex-1 items-center gap-2.5 rounded-card py-2 pl-2.5 text-left"
                        >
                          <RemoteAvatar
                            platform={view.room.platform}
                            url={view.room.avatarUrl}
                            className="h-7 w-7 shrink-0 rounded-full bg-raised object-cover ring-1 ring-line"
                            fallback={
                              <span className="flex h-7 w-7 shrink-0 items-center justify-center rounded-full bg-raised text-meta font-medium text-muted">
                                {(view.room.hostName || confirmedRoomTitle(view) || "?").slice(0, 1).toUpperCase()}
                              </span>
                            }
                          />
                          <span className="min-w-0 flex-1">
                            <span className="block truncate text-body font-medium leading-4 text-ink">
                              {displayRoomTitle(view, t("monitor.titleMissing"), view.room.hostName)}
                            </span>
                            <span className="mt-0.5 flex items-center gap-1.5 text-meta leading-4 text-faint">
                              <span className="truncate">{view.room.hostName}</span>
                            </span>
                          </span>
                        </button>
                        <button
                          type="button"
                          disabled={busy}
                          aria-label={t("watch.placeRoom", { name: view.room.hostName || view.room.roomKey })}
                          aria-haspopup="menu"
                          aria-expanded={picker?.roomId === view.room.id}
                          onClick={(event) => {
                            pickerTrigger.current = event.currentTarget;
                            showPlacement(view.room.id, event.currentTarget.parentElement!);
                            requestAnimationFrame(() => pickerElementRef.current?.querySelector("button")?.focus());
                          }}
                          className="focus-ring grid h-8 w-8 shrink-0 place-items-center rounded-ctl text-faint hover:text-ink"
                        >
                          <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden>
                            <path d="m6 3 5 5-5 5" strokeLinecap="round" strokeLinejoin="round" />
                          </svg>
                        </button>
                      </div>
                  )} />
                </ScrollArea>
              )}

              <footer className="shrink-0 border-t border-line bg-raised/25 p-3">
                <Button
                  size="lg"
                  variant="primary"
                  className="w-full"
                  disabled={busy}
                  onClick={() => {
                    setPicker(null);
                    setAddOpen(true);
                  }}
                >
                  <span className="inline-flex items-center gap-1.5">
                    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.6" aria-hidden>
                      <path d="M8 3v10M3 8h10" strokeLinecap="round" />
                    </svg>
                    {t("watch.panel.addLabel")}
                  </span>
                </Button>
              </footer>
            </div>
          ) : null}
        </div>
      </PageShell>

      <AddRoomDialog open={addOpen} onOpenChange={setAddOpen} onAdded={handleRoomAdded} />

      {panelOpen && !addOpen && picker && filtered.some((view) => view.room.id === picker.roomId)
        ? createPortal(
            <div
              ref={pickerElementRef}
              role="menu"
              aria-label={t("watch.panel.place")}
              className="fixed z-[70] w-[224px] rounded-panel border border-line bg-surface p-2.5 shadow-pop animate-pop"
              style={{
                left: Math.max(8, picker.x - 220),
                top: Math.min(picker.y, window.innerHeight - 210),
              }}
              onPointerEnter={() => window.clearTimeout(pickerTimer.current)}
              onPointerLeave={hidePlacementSoon}
              onBlur={(event) => {
                if (!event.currentTarget.contains(event.relatedTarget)) hidePlacementSoon();
              }}
            >
              <div className="mb-2 px-0.5 text-caption font-medium text-muted">
                {t("watch.panel.place")}
              </div>
              <div className="grid grid-cols-2 gap-2">
                {Array.from({ length: count }).map((_, index) => (
                  <button
                    key={index}
                    type="button"
                    role="menuitem"
                    onClick={() => {
                      const roomId = picker.roomId;
                      setPicker(null);
                      void watchRoom(roomId, index);
                    }}
                    className="focus-ring flex flex-col items-center gap-1 rounded-card border border-line bg-raised px-1.5 py-2.5 text-meta text-muted transition-colors hover:border-accent-line hover:bg-accent-soft hover:text-accent-text"
                  >
                    <MiniLayout tree={effectiveTree} target={index} />
                    <span>{t("watch.cellN", { n: index + 1 })}</span>
                  </button>
                ))}
                {count < MAX_SLOTS ? (
                  <button
                    type="button"
                    role="menuitem"
                    onClick={() => {
                      const roomId = picker.roomId;
                      setPicker(null);
                      void watchRoom(roomId);
                    }}
                    className="focus-ring flex flex-col items-center gap-1 rounded-card border border-dashed border-line-strong bg-surface px-1.5 py-2.5 text-meta text-muted transition-colors hover:border-accent-line hover:bg-accent-soft hover:text-accent-text"
                  >
                    <MiniLayout tree={chatLayoutTree(count + 1, columnChat)} target={count} />
                    <span>{t("watch.panel.placeNew")}</span>
                  </button>
                ) : null}
              </div>
            </div>,
            document.body,
          )
        : null}

      <aside
        onPointerEnter={() => hoverRailChrome(true)}
        onPointerLeave={() => hoverRailChrome(false)}
        className={cx(
          "flex w-12 shrink-0 flex-col border-l border-line bg-surface",
          floatingRail && "absolute inset-y-0 right-0 z-30 transition-transform duration-150",
          floatingRail && !hoverRail && !panelOpen && !layoutOpen &&
            "pointer-events-none translate-x-full has-[:focus-visible]:pointer-events-auto has-[:focus-visible]:translate-x-0",
        )}
      >
        <button
          type="button"
          onClick={() => setPanelOpen((open) => !open)}
          title={t("watch.panel.title")}
          aria-label={t("watch.panel.title")}
          className="focus-ring group flex min-h-0 w-full flex-1 flex-col items-center gap-1 px-1.5 py-2 text-muted hover:text-ink"
        >
          <CandidateRail candidates={candidates} />
          <span className="flex h-8 w-8 shrink-0 items-center justify-center rounded-ctl border border-line text-faint transition-colors group-hover:border-line-strong group-hover:bg-raised group-hover:text-ink">
            <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden>
              {panelOpen ? (
                <path d="m6 3 5 5-5 5" strokeLinecap="round" strokeLinejoin="round" />
              ) : (
                <path d="m10 3-5 5 5 5" strokeLinecap="round" strokeLinejoin="round" />
              )}
            </svg>
          </span>
        </button>

        <div className="flex shrink-0 flex-col items-center gap-1 border-t border-line px-1 py-1.5">
          {single && (
            <>
              <button
                ref={listButton}
                type="button"
                aria-label={rightListAction}
                title={rightListAction}
                aria-pressed={showRightList}
                aria-controls={showRightList ? "watch-danmaku-list" : undefined}
                onClick={() => toggleSingleListAt("right")}
                className={cx(
                  "focus-ring flex h-8 w-8 items-center justify-center rounded-ctl transition-colors",
                  showRightList ? "bg-accent-soft text-accent-text" : "text-faint hover:bg-raised hover:text-ink",
                )}
              >
                <MessageSquareText size={16} aria-hidden />
              </button>
              <button
                type="button"
                aria-label={insideListAction}
                title={insideListAction}
                aria-pressed={listInside}
                onClick={() => toggleSingleListAt("inside")}
                className={cx(
                  "focus-ring flex h-8 w-8 items-center justify-center rounded-ctl transition-colors",
                  listInside ? "bg-accent-soft text-accent-text" : "text-faint hover:bg-raised hover:text-ink",
                )}
              >
                <Captions size={16} aria-hidden />
              </button>
            </>
          )}
          {hasChat && count >= 2 && (
            <button type="button" aria-pressed={columns} aria-disabled={!columnsAvailable}
              aria-label={columnAction} title={columnAction}
              onClick={() => {
                if (!columnsAvailable) return;
                setPanelOpen(false);
                setLayoutOpen(false);
                setColumnChat(!columns);
              }}
              className={cx("focus-ring flex h-8 w-8 items-center justify-center rounded-ctl transition-colors",
                !columnsAvailable ? "cursor-not-allowed text-faint opacity-50" :
                columns ? "bg-accent-soft text-accent-text" : "text-faint hover:bg-raised hover:text-ink")}>
              <PanelsTopLeft size={16} aria-hidden />
            </button>
          )}
          {count >= 2 ? (
            <div className="relative">
              <button
                type="button"
                onClick={() => {
                  setPanelOpen(false);
                  setLayoutOpen((open) => !open);
                }}
                title={`${t("watch.layout.title")} · ${currentLayout.label}`}
                aria-label={`${t("watch.layout.title")} · ${currentLayout.label}`}
                aria-expanded={layoutOpen}
                className={cx(
                  "focus-ring flex h-8 w-8 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink",
                  layoutOpen && "bg-raised text-ink",
                )}
              >
                <LayoutGlyph kind={currentLayout.glyph} />
              </button>
              {layoutOpen ? (
                <>
                  <button
                    type="button"
                    aria-label={t("watch.closeLayout")}
                    onClick={() => setLayoutOpen(false)}
                    className="fixed inset-0 z-30 cursor-default"
                  />
                  <div
                    ref={layoutMenuRef}
                    role="menu"
                    aria-label={t("watch.layout.title")}
                    className="absolute bottom-0 right-full z-40 mr-2 w-[168px] rounded-card border border-line bg-surface p-1 shadow-pop"
                  >
                    <div className="px-2 py-1 text-meta font-medium text-faint">
                      {t("watch.layout.title")}
                    </div>
                    {layoutOptions.map((option) => {
                      const active = option.kind === currentLayout.kind;
                      return (
                        <button
                          key={option.kind}
                          type="button"
                          role="menuitemradio"
                          aria-checked={active}
                          onClick={() => {
                            applyLayout(option.kind);
                            setLayoutOpen(false);
                          }}
                          className={cx(
                            "focus-ring flex w-full items-center gap-2 rounded-ctl px-2 py-1.5 text-left text-caption transition-colors",
                            active
                              ? "bg-accent-soft text-accent-text"
                              : "text-muted hover:bg-raised hover:text-ink",
                          )}
                        >
                          <LayoutGlyph kind={option.glyph} />
                          <span className="flex-1">{option.label}</span>
                          {active ? (
                            <svg width="11" height="11" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.8" aria-hidden>
                              <path d="m3 8.5 3.2 3.2L13 4.8" strokeLinecap="round" strokeLinejoin="round" />
                            </svg>
                          ) : null}
                        </button>
                      );
                    })}
                  </div>
                </>
              ) : null}
            </div>
          ) : null}

          <button
            type="button"
            title={t("watch.compactHint")}
            aria-label={t("watch.compact")}
            aria-pressed={compact}
            onClick={() => setCompact(!compact)}
            className={cx(
              "focus-ring flex h-8 w-8 items-center justify-center rounded-ctl transition-colors",
              compact ? "bg-raised text-ink" : "text-faint hover:bg-raised hover:text-ink",
            )}
          >
            <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
              {compact ? (
                <>
                  <rect x="2.2" y="2.2" width="5" height="5" />
                  <rect x="8.8" y="2.2" width="5" height="5" />
                  <rect x="2.2" y="8.8" width="5" height="5" />
                  <rect x="8.8" y="8.8" width="5" height="5" />
                </>
              ) : (
                <>
                  <rect x="1.6" y="1.6" width="12.8" height="12.8" rx="1.4" />
                  <path d="M8 1.6v12.8M1.6 8h12.8" />
                </>
              )}
            </svg>
          </button>

          <button
            type="button"
            title={t("watch.fullscreenHint")}
            aria-label={fullscreen ? t("watch.exitFullscreen") : t("watch.fullscreen")}
            onClick={() => void toggleFullscreen()}
            className="focus-ring flex h-8 w-8 items-center justify-center rounded-ctl text-faint transition-colors hover:bg-raised hover:text-ink"
          >
            <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden>
              {fullscreen ? (
                <path d="M6 2v4H2M10 2v4h4M6 14v-4H2M10 14v-4h4" strokeLinecap="round" strokeLinejoin="round" />
              ) : (
                <path d="M2 6V2h4M14 6V2h-4M2 10v4h4M14 10v4h-4" strokeLinecap="round" strokeLinejoin="round" />
              )}
            </svg>
          </button>
        </div>
      </aside>

      {floatingRail && !panelOpen && !layoutOpen ? (
        <div
          aria-hidden
          onPointerEnter={() => hoverRailChrome(true)}
          onPointerLeave={() => hoverRailChrome(false)}
          className={cx("absolute bottom-16 right-0 top-12 z-40 w-2", hoverRail && "pointer-events-none")}
        />
      ) : null}

      {drag ? (
        <div
          className="pointer-events-none fixed z-[60] max-w-[220px] truncate rounded-ctl border border-line bg-surface px-2 py-1 text-caption text-ink shadow-pop"
          style={{ left: drag.x + 14, top: drag.y + 12 }}
        >
          {t("watch.cellN", { n: drag.payload.index + 1 })}
        </div>
      ) : null}
    </div>
  );
}

type CellProps = {
  session: ViewSlotInfo;
  room?: RoomView["room"];
  titleMissing: boolean;
  count: number;
  compact: boolean;
  volume: number;
  danmaku: boolean;
  columns: boolean;
  cellWidth: number;
  cellHeight: number;
  showList: boolean;
  listInside: boolean;
  chatLayoutKey: string;
  onSinglePlacement: (placement: SingleDanmakuListMode) => void;
  fullscreen: boolean;
  onFullscreen: () => void;
  onCloseList: () => void;
  onVolume: (volume: number) => void;
  onToggleDanmaku: () => void;
  onQuality: (qn: number) => void;
  onLine: (line: string | null) => void;
  onClose: () => void;
  onRetry: () => Promise<boolean>;
  onDragStart: (event: ReactPointerEvent) => void;
  clockStore: WatchClockStore;
  diagnostics: WatchDiagnostics;
};

function SlotCell({
  session,
  room,
  titleMissing,
  count,
  compact,
  volume,
  danmaku: overlayEnabled,
  columns,
  cellWidth,
  cellHeight,
  showList,
  listInside,
  chatLayoutKey,
  onSinglePlacement,
  fullscreen,
  onFullscreen,
  onCloseList,
  onVolume,
  onToggleDanmaku,
  onQuality,
  onLine,
  onClose,
  onRetry,
  onDragStart,
  clockStore,
  diagnostics,
}: CellProps) {
  const { t, i18n } = useTranslation();
  const languageCode = (i18n.resolvedLanguage ?? i18n.language ?? "").toLowerCase();
  const textRuntime = useMemo<WatchTextRuntime>(
    () => ({
      english: languageCode.startsWith("en"),
      t: (key, params) => String(params ? t(key, params) : t(key)),
    }),
    [languageCode, t],
  );
  const lastMediaSnapshotRef = useRef<SourceReloadSnapshot | null>(null);
  const reloadCauseRef = useRef<{ url: string; cause: WatchReloadCause } | null>(null);
  const sawReconnectPlaceholderRef = useRef(false);
  const currentMediaSnapshot: SourceReloadSnapshot = {
    url: session.url,
    requestedQn: session.requestedQn,
    line: session.line,
    preferredLine: session.preferredLine,
    status: session.status,
    retryAt: session.retryAt,
  };
  let reloadCause: WatchReloadCause = "open";
  if (session.url) {
    if (reloadCauseRef.current?.url !== session.url) {
      const pendingCause = diagnostics.consumeReloadIntent(session.roomId);
      const cause = classifySourceReload(
        lastMediaSnapshotRef.current,
        currentMediaSnapshot,
        pendingCause,
        sawReconnectPlaceholderRef.current,
      );
      reloadCauseRef.current = { url: session.url, cause };
      lastMediaSnapshotRef.current = currentMediaSnapshot;
      sawReconnectPlaceholderRef.current = false;
    }
    reloadCause = reloadCauseRef.current.cause;
  } else if (lastMediaSnapshotRef.current) {
    // 后端换源/重连会短暂清空 url 并显示占位；这不等于用户关房，计时仍保留。
    sawReconnectPlaceholderRef.current = true;
  }
  // 侧栏默认让出画面，播放器的弹幕开关可另开叠加，不改动原来的分屏偏好。
  const [overlayWithList, setOverlayWithList] = useState(false);
  const [aspect, setAspect] = useState(0);
  const [placement, setPlacement] = useState<ChatPlacement>("auto");
  const [hidden, setHidden] = useState(false);
  const [folded, setFolded] = useState(false);
  const [reader] = useState(createColumnReader);
  const reading = useSyncExternalStore(reader.subscribe, reader.isReading);
  const [passwordOpen, setPasswordOpen] = useState(false);
  const [loginOpen, setLoginOpen] = useState(false);
  const [dockOverlay, setDockOverlay] = useState(false);
  const historyButton = useRef<HTMLButtonElement>(null);
  const layout = columns ? columnLayout(placement, aspect, cellWidth, cellHeight, folded) : null;
  const columnInside = columns && layout?.inside === true;
  const singleInside = !columns && listInside;
  const inside = columnInside || singleInside;
  const rightListOpen = !columns && showList && !listInside;
  const docked = columns && layout?.inside === false && layout.videoHeight < cellHeight;
  const supportsChat = supportsSlotChat(room?.platform);
  const showOverlay = !supportsChat ? false : columns
    ? layout?.inside === false && dockOverlay
    : singleListCanvasVisible(showList, singleInside, overlayWithList, overlayEnabled);
  const danmaku = supportsChat && (columns || showList || showOverlay);
  // 切布局、切单路位置或开关列表时清理阅读与临时状态；拖列宽、全屏、换位保持原样。
  useLayoutEffect(() => {
    setPlacement("auto");
    setHidden(false);
    setFolded(false);
    setDockOverlay(false);
    setOverlayWithList(false);
    if (!columns) setAspect(0);
    reader.move(null);
  }, [chatLayoutKey, columns, reader]);
  const read = useCallback((position: ReadingPosition | null) => {
    reader.move(position);
    if (!position && inside) historyButton.current?.focus({ preventScroll: true });
  }, [inside, reader]);
  const live = useMemo(() => createLiveDanmaku(session.roomId, session.viewGeneration), [session.roomId, session.viewGeneration]);
  const keepHistory = columns || (count === 1 && danmaku);
  useLayoutEffect(() => {
    live.setHistoryEnabled(keepHistory);
    return () => live.setHistoryEnabled(false);
  }, [live, keepHistory, columns]);
  useLayoutEffect(() => {
    if (danmaku) return live.connect(onDanmakuBatch);
  }, [live, danmaku]);
  const danmakuConnection = useDanmakuConnection(session.roomId, danmaku);
  const danmakuFaultKey =
    danmaku && danmakuConnection ? (DANMAKU_FAULT_KEYS[danmakuConnection] ?? null) : null;
  const [fatalState, setFatalState] = useState<{ sourceKey: string; detail: string } | null>(null);
  // 点击重试清掉 fatal 后等待后端切掉旧失效源，避免瞬间重挂旧源再次 404。
  const [retryingSource, setRetryingSource] = useState<string | null>(null);
  const [fill, setFill] = useState(false);
  // 能力清单按房间+目标档位缓存；异步回包按源代次只允许最新请求提交。
  const [optionsGate] = useState(() => new WatchRequestGate());
  const [optionsCache, setOptionsCache] = useState<{
    key: string;
    qualities: QualityInfo[];
    lines: LineInfo[];
  } | null>(null);
  const sourceGeneration = session.sourceGeneration?.trim() ?? "";
  const currentSourceGeneration = sourceGeneration || null;
  const optionsKey = streamOptionsKey(session.roomId, session.requestedQn);
  const published = publishedWatchOptions(room?.platform, session);
  const queryOptions = published === undefined;
  const options = queryOptions ? (optionsCache?.key === optionsKey ? optionsCache : null) : published;
  const qualities = options?.qualities ?? [];
  const lines = options?.lines ?? null;
  const optionsPendingRef = useRef<{ key: string; token: number } | null>(null);
  const optionsLoadedRef = useRef<string | null>(null);
  const optionsCursorRef = useRef<WatchOptionsCursor | null>(null);
  const currentOptionsKeyRef = useRef(optionsKey);
  currentOptionsKeyRef.current = optionsKey;
  const currentSourceGenerationRef = useRef(currentSourceGeneration);
  currentSourceGenerationRef.current = currentSourceGeneration;
  const fetchOptions = useCallback(() => {
    if (!queryOptions) return;
    const roomId = session.roomId;
    const qn = session.requestedQn;
    const key = streamOptionsKey(roomId, qn);
    const token = optionsGate.next();
    const request: WatchOptionsRequest = {
      token,
      key,
      sourceGeneration: currentSourceGeneration,
    };
    optionsPendingRef.current = { key, token };
    roomStreamOptions(roomId, qn)
      .then((next) => {
        if (optionsPendingRef.current?.token === token) optionsPendingRef.current = null;
        if (
          !optionsResponseApplies({
            request,
            gate: optionsGate,
            currentKey: currentOptionsKeyRef.current,
            currentSourceGeneration: currentSourceGenerationRef.current,
          })
        ) {
          return;
        }
        optionsLoadedRef.current = key;
        setOptionsCache({ key, qualities: next.qualities, lines: next.lines });
      })
      .catch(() => {
        if (optionsPendingRef.current?.token === token) optionsPendingRef.current = null;
        // 旧源或旧请求报错只丢弃，不清空当前源已加载的清单。
      });
  }, [
    queryOptions,
    currentSourceGeneration,
    optionsGate,
    session.roomId,
    session.requestedQn,
  ]);
  useEffect(() => {
    return () => {
      optionsGate.cancel();
      optionsCursorRef.current = null;
      optionsPendingRef.current = null;
      optionsLoadedRef.current = null;
    };
  }, [optionsGate, queryOptions]);
  useEffect(() => {
    if (!queryOptions) return;
    const key = streamOptionsKey(session.roomId, session.requestedQn);
    const decision = nextOptionsRefreshState({
      previous: optionsCursorRef.current,
      key,
      sourceGeneration: currentSourceGeneration,
    });
    optionsCursorRef.current = decision.state;
    if (decision.refresh) fetchOptions();
  }, [
    currentSourceGeneration,
    fetchOptions,
    optionsGate,
    queryOptions,
    session.roomId,
    session.requestedQn,
  ]);
  const ensureOptions = useCallback(() => {
    const key = streamOptionsKey(session.roomId, session.requestedQn);
    if (optionsLoadedRef.current === key || optionsPendingRef.current?.key === key) return;
    fetchOptions();
  }, [fetchOptions, session.roomId, session.requestedQn]);
  const retryIn = useSecondsLeft(session.retryAt);

  const actualLabels = buildWatchActualLabels({ session, runtime: textRuntime });
  const actualCodec = buildWatchActualCodec(session);
  const actualFormat = buildWatchActualFormat(session);
  const qualityOptions = buildWatchQualityOptions({
    qualities,
    requestedQn: session.requestedQn,
    targetLabel: session.targetLabel,
    runtime: textRuntime,
  });
  const qualityTarget = buildWatchQualityTarget({
    requestedQn: session.requestedQn,
    targetLabel: session.targetLabel,
    relation: session.qualityRelation,
    qualities,
    runtime: textRuntime,
  });
  const targetQuality = findWatchTargetQuality(
    qualities,
    session.requestedQn,
    session.targetLabel,
  );
  const sourceHint = soopSourceHint(room?.platform, lines);
  const lineDisplay = buildWatchLineDisplay({
    lines,
    preferredLine: session.preferredLine,
    actualLine: session.line,
    qualityReason: session.qualityReason,
    runtime: textRuntime,
  });
  const qualityReasonText = buildWatchQualityReasonText({
    reason: session.qualityReason,
    relation: session.qualityRelation,
    targetQuality,
    actualLineLabel: lineDisplay.actual,
    runtime: textRuntime,
  });
  const sourceKey = watchSourceKey(session.roomId, session.url, sourceGeneration);
  const fatal =
    fatalState && sourceKey && fatalState.sourceKey === sourceKey ? fatalState.detail : null;
  const currentSourceKeyRef = useRef<string | null>(sourceKey);
  currentSourceKeyRef.current = sourceKey;
  const onPlaybackFeedback = useCallback(
    (decoded: boolean, reason?: string) => {
      if (!sourceKey || currentSourceKeyRef.current !== sourceKey) return;
      const target = playbackFeedbackTarget(
        { slot: session.slot, roomId: session.roomId, sourceGeneration },
        decoded,
      );
      if (!target) return;
      void viewPlaybackFeedback(
        target.slot,
        target.roomId,
        target.sourceGeneration,
        target.decoded,
        reason,
      ).catch(() => undefined);
    },
    [session.roomId, session.slot, sourceGeneration, sourceKey],
  );
  const onSourceFatal = useCallback(
    (detail: string) => {
      if (!sourceKey || currentSourceKeyRef.current !== sourceKey) return;
      setFatalState({ sourceKey, detail });
    },
    [sourceKey],
  );

  useEffect(() => {
    setFatalState((current) =>
      current && current.sourceKey !== sourceKey ? null : current,
    );
    setRetryingSource((pending) => (pending !== null && pending !== sourceKey ? null : pending));
  }, [sourceKey]);

  useEffect(() => {
    if (session.status === "error") setRetryingSource(null);
  }, [session.status]);

  const triggerRetry = () => {
    const staleSource = sourceKey ?? session.url;
    setFatalState(null);
    if (staleSource) setRetryingSource(staleSource);
    void onRetry().then((ok) => {
      if (!ok) setRetryingSource(null);
    });
  };
  const waitingForRetry =
    retryingSource !== null && sourceKey !== null && sourceKey === retryingSource;
  // 仅展示结构化状态：修复类等待不自动轮询，由用户修复后重试或后端唤醒。
  const waitingReason = session.waitingReason ?? "";
  const repairWaiting =
    waitingReason === "proxy_repair" ||
    waitingReason === "repair" ||
    waitingReason === "proxy_config" ||
    waitingReason === "proxy_restricted";
  const networkWaiting =
    waitingReason === "network_wait" ||
    waitingReason === "network" ||
    waitingReason === "proxy_unavailable";
  const proxyErrorLabel =
    session.errorCode && session.errorCode.startsWith("proxy_")
      ? t("proxy.codes." + session.errorCode, { defaultValue: session.error ?? session.errorCode })
      : null;
  const fatalDisplay = fatal ? formatPlaybackError(fatal, "live", (key) => t(key), i18n.resolvedLanguage ?? i18n.language) : null;
  const failure = fatalDisplay ?? (proxyErrorLabel
    ? { summary: sanitizeDisplayText(proxyErrorLabel), hint: t("watch.playbackError.liveHintNetwork") }
    : formatViewFailure(session.errorCode, session.error, textRuntime.t));
  const errorDetail = failure?.summary;
  const errorDetailTitle = fatalDisplay?.diagnostic
    ? `${fatalDisplay.summary} (${fatalDisplay.diagnostic})`
    : errorDetail ?? undefined;
  const terminalRepair =
    session.status === "error" &&
    (session.errorCode === "proxy_config" || session.errorCode === "proxy_restricted" || repairWaiting);
  const errorHintText =
    terminalRepair && !fatal
      ? t("watch.status.repairHint")
      : failure?.hint ?? (errorDetail ? null : t("watch.status.errorHint"));
  const fallbackQualityItems: DropdownItem[] = [
    ...qualityOptions.map((option) => ({
      key: "fallback-qn:" + option.value,
      label: option.label,
      hint: option.hint,
      disabled: option.disabled,
      icon:
        option.value === session.requestedQn ? (
          <Check size={15} className="text-accent-text" />
        ) : (
          <span />
        ),
      onSelect: option.disabled ? undefined : () => onQuality(option.value),
    })),
    {
      key: "fallback-qn:0",
      label: t("watch.qn.auto"),
      icon:
        session.requestedQn === 0 ? (
          <Check size={15} className="text-accent-text" />
        ) : (
          <span />
        ),
      onSelect: () => onQuality(0),
    },
  ];
  const cellTitle = titleMissing ? t("monitor.titleMissing") : (room?.title ?? t("watch.unknownRoom"));

  const playerReady = !!sourceKey && !fatal && !waitingForRetry && session.status !== "error";
  const showColumn = columns && playerReady;
  const showDock = showColumn && docked;
  const showSingleChat = singleInside && playerReady;
  const insideChatAvailable = columns ? showColumn && columnInside : showSingleChat;
  const chatNoticeVisible = columns
    ? showColumn && (columnInside || showDock)
    : singleInside
      ? hidden || showSingleChat
      : rightListOpen;
  const name = room?.hostName || cellTitle;
  const messages: ColumnMessages = {
    live, name, reading, reader, onRead: read,
    notice: danmakuFaultKey ? t(danmakuFaultKey) :
      danmakuConnection === "connecting" ? t("watch.danmakuList.connecting") : null,
  };
  const singleColumnSettings: ColumnSettings | undefined = showList ? {
    placement: singleInside ? "inside" : "auto",
    inside: singleInside,
    onPlacement: ignoreColumnPlacement,
    single: true,
    onSinglePlacement,
  } : undefined;
  const columnChatSettings: ColumnSettings | undefined = columns ? {
    placement,
    inside: columnInside,
    onPlacement: setPlacement,
  } : singleColumnSettings;
  // 只有多路分列需要测量画幅；单路右栏与画内位置都不传 onAspect。
  const playerColumnChat = columnChatSettings ? {
    settings: columnChatSettings,
    messages: inside && !hidden ? messages : undefined,
    ...(columns ? { onAspect: setAspect } : {}),
  } : undefined;
  const avatar = (
    <RemoteAvatar
      platform={room?.platform ?? ""}
      url={room?.avatarUrl}
      className="h-5 w-5 shrink-0 rounded-full object-cover ring-1 ring-white/20"
      fallback={<span className="h-5 w-5 shrink-0 rounded-full bg-white/15" />}
    />
  );
  const video = (
    <section
      data-watch-cell=""
      style={showDock ? { flex: "none", height: layout.videoHeight } : undefined}
      className={[
        "group relative flex h-full min-w-0 flex-1 flex-col overflow-hidden bg-black transition-[border-color,box-shadow] duration-200",
        compact ? "rounded-none border-0" : "rounded-card border border-white/10",
      ].join(" ")}
    >
      <header className="pointer-events-none absolute inset-x-0 top-0 z-20 flex h-9 items-center gap-2 bg-gradient-to-b from-black/55 via-black/20 to-transparent px-2.5 opacity-0 transition-opacity duration-200 [text-shadow:0_1px_2px_rgba(0,0,0,0.7)] group-hover:opacity-100 group-focus-within:opacity-100">
        {count > 1 && <span
          onPointerDown={onDragStart}
          title={t("watch.dragHint")}
          className={[
            "pointer-events-auto flex h-7 w-5 shrink-0 touch-none items-center justify-center rounded-badge text-white/45 drop-shadow-[0_1px_1.5px_rgba(0,0,0,0.6)] transition-colors",
            "cursor-grab hover:bg-white/10 hover:text-white active:cursor-grabbing",
          ].join(" ")}
        >
          <svg width="6" height="12" viewBox="0 0 6 12" fill="currentColor" aria-hidden>
            <circle cx="1.5" cy="2" r="1" />
            <circle cx="4.5" cy="2" r="1" />
            <circle cx="1.5" cy="6" r="1" />
            <circle cx="4.5" cy="6" r="1" />
            <circle cx="1.5" cy="10" r="1" />
            <circle cx="4.5" cy="10" r="1" />
          </svg>
        </span>}
        {avatar}
        <div className="pointer-events-auto min-w-0 flex-1 leading-tight">
          <div
            className="truncate text-caption font-medium text-white/90 [text-shadow:0_1px_2px_rgba(0,0,0,0.5)]"
            title={cellTitle}
          >
            {cellTitle}
          </div>
        </div>

        {insideChatAvailable && !hidden && (
          <button ref={historyButton} type="button" aria-expanded={reading}
            className="focus-ring pointer-events-auto flex h-7 w-7 shrink-0 items-center justify-center rounded-ctl text-white/90 hover:bg-white/10"
            title={t("watch.columnChat.read", { room: name })} aria-label={t("watch.columnChat.read", { room: name })}
            onClick={() => {
              const rows = live.getSnapshot();
              read(reading ? null : { id: rows.at(-1)?.id ?? 0, offset: 0, through: rows.at(-1)?.id ?? 0 });
            }}>
            <MessageSquareText size={16} aria-hidden />
          </button>
        )}
        <PlayerButton label={t("watch.close")} tone="danger" onClick={onClose}>
          <svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" strokeWidth="1.5" aria-hidden>
            <path d="M1.5 1.5l7 7M8.5 1.5l-7 7" strokeLinecap="round" />
          </svg>
        </PlayerButton>
      </header>

      <div className="relative min-h-0 flex-1 bg-black">
        {sourceKey && !fatal && !waitingForRetry && session.status !== "error" ? (
          <Player
            key={sourceKey}
            url={session.url!}
            livePlaybackMode={session.playbackMode}
            volume={volume}
            onVolumeChange={onVolume}
            watchClock={{
              store: clockStore,
              roomId: session.roomId,
              diagnostics,
              reloadCause,
            }}
            fit={fill ? "cover" : "contain"}
            onToggleFit={() => setFill((value) => !value)}
            onReload={triggerRetry}
            onMenuOpen={ensureOptions}
            quality={{
              value: session.requestedQn,
              options: qualityOptions,
              actual: actualLabels.actual,
              actualShort: actualLabels.actualShort,
              target: qualityTarget,
              relation: session.qualityRelation,
              reasonText: qualityReasonText,
              codec: actualCodec,
              format: actualFormat,
              onChange: onQuality,
            }}
            lines={{
              value: lineDisplay.value,
              options: lineDisplay.options,
              actual: lineDisplay.actual,
              fallbackText: lineDisplay.fallbackText,
              sourceHint: sourceHint ? t(sourceHint) : undefined,
              onChange: onLine,
            }}
            onPlaybackFeedback={onPlaybackFeedback}
            onFatal={onSourceFatal}
            workspaceFullscreen={{ active: fullscreen, toggle: onFullscreen }}
            columnChat={playerColumnChat}
            supportsDanmaku={supportsChat}
            danmakuEnabled={inside ? !hidden : showOverlay}
            danmakuToggleLabel={inside ? t(hidden ? "watch.columnChat.show" : "watch.columnChat.hide") : showList || columns
              ? t(showOverlay ? "watch.danmakuList.hideOverlay" : "watch.danmakuList.showOverlay")
              : undefined}
            danmakuIdentityPending={danmaku && danmakuConnection === "connected_unverified"}
            onToggleDanmaku={!supportsChat ? undefined : inside ? () => {
              reader.move(null);
              setHidden(!hidden);
            } : columns ? () => setDockOverlay(!dockOverlay)
              : showList ? () => setOverlayWithList((value) => !value) : onToggleDanmaku}
            overlay={supportsChat &&
              <div className="pointer-events-none absolute inset-0">
                <DanmakuCanvas live={live} enabled={showOverlay} />
              </div>
            }
          />
        ) : (
          <div className="flex h-full flex-col items-center justify-center gap-2 px-4 text-center">
            {session.status === "error" || fatal ? (
              <>
                <span className="text-body text-rec">
                  {terminalRepair && !fatal ? t("watch.status.repairRequired") : t("watch.status.error")}
                </span>
                {errorDetail ? (
                  <span
                    className="line-clamp-3 max-w-full break-words wrap-anywhere text-meta text-white/40"
                    title={errorDetailTitle}
                  >
                    {errorDetail}
                  </span>
                ) : null}
                {errorHintText ? (
                  <span className="max-w-full text-caption text-white/55">{errorHintText}</span>
                ) : null}
                <Button
                  size="sm"
                  variant="secondary"
                  onClick={triggerRetry}
                >
                  {t("watch.retry")}
                </Button>
                {room?.platform === "soop" && isSoopRoomPasswordErrorCode(session.errorCode) &&
                  <Button size="sm" variant="secondary" onClick={() => setPasswordOpen(true)}>{t("soop.room")}</Button>}
                {room?.platform === "soop" && session.errorCode === "soop_login" &&
                  <Button size="sm" variant="secondary" onClick={() => setLoginOpen(true)}>{t("soop.submit")}</Button>}
                <DropdownMenu
                  label={qualityTarget ?? t("watch.playback.quality")}
                  ariaLabel={t("watch.playback.quality")}
                  variant="dark"
                  size="sm"
                  items={fallbackQualityItems}
                />
              </>
            ) : repairWaiting ? (
              <>
                <span className="text-body text-warn">{t("watch.status.waitingRepair")}</span>
                {errorDetail ? (
                  <span
                    className="line-clamp-3 max-w-full break-words wrap-anywhere text-meta text-white/40"
                    title={errorDetail}
                  >
                    {errorDetail}
                  </span>
                ) : null}
                <span className="max-w-full text-caption text-white/55">{t("watch.status.repairHint")}</span>
                <Button size="sm" variant="secondary" onClick={triggerRetry}>
                  {t("watch.retry")}
                </Button>
              </>
            ) : (
              <>
                <span className="h-4 w-4 animate-spin rounded-full border-2 border-white/20 border-t-accent" />
                <span className="text-caption text-white/60">
                  {networkWaiting
                    ? t("watch.status.waitingNetwork")
                    : session.status === "reconnecting"
                      ? retryIn && retryIn > 0
                        ? t("watch.status.retryIn", { n: retryIn })
                        : t("watch.status.reconnecting")
                      : t("watch.status.starting")}
                </span>
                {networkWaiting && retryIn && retryIn > 0 ? (
                  <span className="text-meta tabular-nums text-white/45">
                    {t("watch.status.retryIn", { n: retryIn })}
                  </span>
                ) : null}
                {errorDetail ? (
                  <span
                    className="line-clamp-3 max-w-full break-words wrap-anywhere text-meta text-white/35"
                    title={errorDetail}
                  >
                    {errorDetail}
                  </span>
                ) : null}
              </>
            )}
          </div>
        )}
        {danmakuFaultKey && !chatNoticeVisible ? (
          <div
            role="status"
            title={t(danmakuFaultKey)}
            className={cx(
              MEDIA_CORNER_BADGE_SURFACE,
              "pointer-events-auto absolute bottom-2 left-2 z-10 w-fit max-w-[calc(100%-1rem)] px-1.5 py-[3px] text-meta leading-4 text-white/95",
            )}
          >
            <span className="line-clamp-2 break-words wrap-anywhere">
              {t(danmakuFaultKey)}
            </span>
          </div>
        ) : null}
      </div>
    </section>
  );

  return (
    <div className={cx("flex h-full w-full", showDock && "flex-col")}>
      {video}
      {loginOpen && room?.platform === "soop" && <SoopSignInDialog close={() => setLoginOpen(false)} onSuccess={triggerRetry}/>}
      {passwordOpen && room?.platform === "soop" && <SoopRoomPassword watching room={room} close={() => setPasswordOpen(false)} granted={triggerRetry}/>}
      {showDock && (
        <ColumnDock {...messages}
          avatar={avatar}
          platform={room && cellWidth >= 310 ? t("platformName." + room.platform) : undefined}
          folded={folded}
          onFold={() => {
            reader.move(null);
            setFolded(!folded);
          }}
        />
      )}
      {rightListOpen && (
        <DanmakuList
          live={live}
          compact={compact}
          notice={danmakuFaultKey ? t(danmakuFaultKey)
            : danmakuConnection === "connected_unverified" ? t("watch.danmakuStatus.huyaPending")
            : danmakuConnection === "connecting" ? t("watch.danmakuList.connecting")
            : null}
          onClose={onCloseList}
        />
      )}
    </div>
  );
}


/** 候选放置器里的小版式图：画出当前切法，并把目标格点亮。 */
function MiniLayout({ tree, target }: { tree: SplitNode; target: number }) {
  const { cells } = computeLayout(tree, 100, 64, { pad: 0, gap: 2.5, preview: true });
  return (
    <svg viewBox="0 0 100 64" className="h-8 w-full" aria-hidden>
      {Array.from(cells.entries()).map(([index, rect]) => (
        <rect
          key={index}
          x={rect.left}
          y={rect.top}
          width={rect.width}
          height={rect.height}
          rx={3}
          fill={index === target ? "var(--c-accent)" : "var(--c-line-strong)"}
          opacity={index === target ? 0.9 : 0.55}
        />
      ))}
    </svg>
  );
}


// 窄栏只是展开按钮的预览。完整候选列表在可滚动的面板内。
function CandidateRail({ candidates }: { candidates: RoomView[] }) {
  const rail = useRef<HTMLSpanElement>(null);
  const [visible, setVisible] = useState(0);
  useLayoutEffect(() => {
    const element = rail.current;
    if (!element) return;
    const observer = new ResizeObserver(([entry]) => {
      // h-7 + gap-1.5，随根字号和窗口高度变化。
      const rem = parseFloat(getComputedStyle(document.documentElement).fontSize);
      setVisible(Math.ceil(entry.contentRect.height / (2.125 * rem)));
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  return (
    <span ref={rail} className="flex min-h-0 w-full flex-1 flex-col items-center gap-1.5 overflow-hidden pt-0.5">
      {candidates.slice(0, visible).map((view) => (
        <RemoteAvatar
          key={view.room.id}
          platform={view.room.platform}
          url={view.room.avatarUrl}
          className="h-7 w-7 shrink-0 rounded-full bg-raised object-cover ring-2 ring-surface"
          fallback={<span className="h-7 w-7 shrink-0 rounded-full bg-raised ring-2 ring-surface" />}
        />
      ))}
    </span>
  );
}
