import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { ListTodo, Monitor, Radio, UserCheck, Video } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Button, cx } from "../../components/ui/Controls";
import EmptyArt from "../../components/ui/EmptyArt";
import PageEmpty from "../../components/ui/PageEmpty";
import { PageShell } from "../../components/ui/PageShell";
import {
  autoMergeItems,
  finalizeRetry,
  isTauri,
  onAutoMergeChanged,
  onWindowVisibility,
  postCancel,
  postRetry,
  recordStop,
  roomsList,
  sessionBurnRetry,
  taskCenter,
  taskRunEvents,
  type AutoMergeItem,
  type Incident,
  type TaskCenter,
  type TaskEvent,
  type TaskEventHit,
  type TaskView,
} from "../../lib/ipc";
import { pollWhileVisible } from "../../lib/windowPolling";
import { useNotify } from "../../lib/notify";
import { lineText, qualityText } from "../../lib/platformText";
import { isProxyError } from "../../lib/appNoticeFormat";
import { recordingCodecLabel, sourceFormatLabel } from "../../lib/codecSupport";
import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";
import type { RoomView } from "../../lib/bindings/RoomView";
import type { RunRoom } from "../../lib/bindings/RunRoom";
import type { RunView } from "../../lib/bindings/RunView";
import { datetime as formatTime } from "../recording/recordingTime";
import { formatRecordingReport, reportIdForRun } from "../recording/recordingReport";
import { useRecordingReports } from "../recording/useRecordingReports";
import { mediaSpecLabel } from "../recording/mediaSpec";
import { recordingTaskId } from "../monitor/liveDuration";
import { recordingForRun } from "./runStatus";
import {
  createStartingHandoffMemory,
  expandTaskReportChangedIds,
  formatRunDiagnostics,
  resolveRunMediaSpec,
  transitionSelection,
} from "./mergePresentation";
import { createAutoMergeRefresh } from "./autoMergePlan";
import { subscribeAutoMergeRefresh } from "./autoMergeRuntime";
import PlatformOverview from "./PlatformOverview";
import TaskDetailDrawer from "./TaskDetailDrawer";
import TaskEventSearchDialog from "./TaskEventSearchDialog";
import TaskActionConfirmDialog from "./TaskActions";
import TaskList from "./TaskList";
import {
  acquireSessionRetry,
  activeRetryBusyKeys,
  cancelFeedbackKey,
  hasSessionRetry,
  releaseSessionRetry,
  retryDoneNoticeKey,
  retryRevealDecision,
  retryStartedNoticeKey,
  runDetailBusy,
  startRetryAction,
  subscribeRetryGuards,
} from "./taskActionFlow";
import {
  cancelModeOf,
  currentAutoPost,
  isCancelableTask,
  retryActionKindOf,
  retryActionLabelKey,
  retryableTaskAllowed,
} from "./taskDetail";
import {
  createTaskLoadScheduler,
  historyLimitAfterLoadFailure,
  type TaskLoadKind,
} from "./taskLoadScheduler";
import {
  appendTimelineWindow,
  emptyTimelineWindow,
  initialDetailFetchDecision,
  initialTimelineWindow,
  prependTimelineWindow,
  shouldPollTimelineWindow,
  TIMELINE_CATCHUP_PAGE_LIMIT,
  type TimelineWindow,
} from "./taskTimeline";
import {
  canSettleRoomViewsRestore,
  fetchIdleTaskPageData,
  shouldFetchRoomViews,
} from "./taskPolling";
import { parsePublishedUnregistered } from "../../lib/describeError";
import { formatTaskActionError, formatTaskFailureDisplay } from "./taskEventText";
import { recallTasksView, rememberTasksViewIfActive } from "./tasksViewMemory";
import {
  ACTIVE_RUN_STATES,
  clipOrdinal,
  clipText,
  formatBytes,
  formatDuration,
  formatElapsed,
  localizedTaskText,
  platformName,
  progressOf,
  taskKindLabel,
  taskMessageTranslator,
} from "./TaskPresentation";
import {
  accountMetricDisplay,
  actionLockKey,
  allLocationRuns,
  createDefaultSorts,
  DEFAULT_FILTERS,
  fallbackPlatformLabel,
  findRunForHit,
  findRunInCenter,
  incompletePendingLabel,
  incidentDetailText,
  incidentTitleText,
  knownPlatformIds,
  nextSort,
  normalizePlatformFilter,
  pickSeedTab,
  platformMetricSummary,
  platformRoomMetricSummary,
  retryRevealState,
  revealRouteForRun,
  selectionAutoCloseReason,
  selectionAutoCloseReturnsPlatformFocus,
  showRecordingsFilters,
  summaryCounts,
  validateActionRequest,
  validQueuedAt,
  type ActionRequest,
  type IncidentDetailContext,
  type ListFilters,
  type SortMap,
  type TaskTab,
} from "./taskListLogic";
import {
  createTaskDrawerFocusOrigin,
  createTaskFocusController,
  createTaskListFocusOrigin,
  type TaskListFocusSource,
} from "./taskFocus.ts";
import "./tasksPage.css";

const HISTORY_PAGE = 100;
const HISTORY_MAX = 1_000;
const EVENT_PAGE = 200;
const HISTORY_VIEWPORT = 420;
const HISTORY_ROW = 56;
const HISTORY_OVERSCAN = 6;
const RETRY_REVEAL_POLL_MS = 250;
const RETRY_REVEAL_MAX_ATTEMPTS = 12;

type DetailTab = "overview" | "timeline" | "segments" | "diagnostics";
type LoadResult = {
  ok: boolean;
  stale: boolean;
  partial?: boolean;
  center?: TaskCenter;
};

const EMPTY_VIEWS: Record<string, RoomView> = {};

const EMPTY_CENTER: TaskCenter = {
  generatedAt: 0,
  summary: { rooms: 0, live: 0, recording: 0, queued: 0, running: 0, failed: 0, incidents: 0 },
  platforms: [],
  system: { ffmpegOk: false, diskFreeBytes: null, diskLow: false, mediaRoot: "" },
  running: [],
  queued: [],
  history: [],
  attentionRuns: [],
  historyHasMore: false,
  incidents: [],
};

export default function TasksPage({
  seed,
  onSeedApplied,
  onOpenSettings,
  onOpenRoomFiles,
  onOpenMonitor,
  onOpenRoom,
}: {
  seed?: { roomId: string; nonce: number } | null;
  onSeedApplied?: () => void;
  onOpenSettings?: (page: "account" | "storage" | "system", platform?: string) => void;
  onOpenRoomFiles?: (roomId: string) => void;
  onOpenMonitor?: () => void;
  onOpenRoom?: (roomId: string) => void;
}) {
  const { t, i18n } = useTranslation();
  const notify = useNotify();
  // 切离主页面再返回时恢复上次页签/筛选上下文；显式从房间进入的应用临时视图
  // 只覆盖当前展示，排序/分页与离页后返回的长期视图记忆仍沿用上次状态。
  const rememberedViewRef = useRef<ReturnType<typeof recallTasksView> | undefined>(undefined);
  if (rememberedViewRef.current === undefined) {
    rememberedViewRef.current = recallTasksView();
  }
  const rememberedView = rememberedViewRef.current;
  const [seededView, setSeededView] = useState(() => Boolean(seed));
  const endSeededView = useCallback(() => setSeededView(false), []);
  const [center, setCenter] = useState<TaskCenter>(EMPTY_CENTER);
  const [allAutoMergeTodos, setAutoMergeTodos] = useState<AutoMergeItem[]>([]);
  const [views, setViews] = useState<Record<string, RoomView>>({});
  const [loaded, setLoaded] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [stale, setStale] = useState(false);
  const [viewsUnavailable, setViewsUnavailable] = useState(true);
  const [autoMergeUnavailable, setAutoMergeUnavailable] = useState(true);
  const [unsupported, setUnsupported] = useState(() => !isTauri());
  const [tab, setTab] = useState<TaskTab>(rememberedView?.tab ?? "running");
  const [filters, setFilters] = useState<ListFilters>(() =>
    rememberedView ? { ...rememberedView.filters } : { ...DEFAULT_FILTERS },
  );
  const [sorts, setSorts] = useState<SortMap>(() => {
    if (!rememberedView) return createDefaultSorts();
    return {
      running: { ...rememberedView.sorts.running },
      queued: { ...rememberedView.sorts.queued },
      pending: { ...rememberedView.sorts.pending },
      history: { ...rememberedView.sorts.history },
    };
  });
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [detailTab, setDetailTab] = useState<DetailTab>("overview");
  const [locatedEventId, setLocatedEventId] = useState<number | undefined>(undefined);
  const [searchOpen, setSearchOpen] = useState(false);
  const [centerLoaded, setCenterLoaded] = useState(false);
  const [historyLimit, setHistoryLimit] = useState(() => {
    const remembered = rememberedView?.historyLimit ?? HISTORY_PAGE;
    return Math.min(HISTORY_MAX, Math.max(HISTORY_PAGE, remembered));
  });
  const [loadingMore, setLoadingMore] = useState(false);
  const [seedRoom, setSeedRoom] = useState<string | null>(null);
  const [confirmRequest, setConfirmRequest] = useState<ActionRequest | null>(null);
  const [busyKeys, setBusyKeys] = useState<Set<string>>(
    () => new Set(activeRetryBusyKeys()),
  );
  const recordingsReturnRef = useRef<{ tab: TaskTab; filters: ListFilters } | null>(
    rememberedView?.recordingsReturn ?? null,
  );
  const [detailEvents, setDetailEvents] = useState<TaskEvent[]>([]);
  const [detailEventsHasMore, setDetailEventsHasMore] = useState(false);
  const [detailEventsLoading, setDetailEventsLoading] = useState(false);
  const [detailEventsLoadingMore, setDetailEventsLoadingMore] = useState(false);
  const [detailEventsError, setDetailEventsError] = useState(false);
  const [detailHasNewer, setDetailHasNewer] = useState(false);
  const [detailHistoryPinned, setDetailHistoryPinned] = useState(false);
  const [detailLatestLoading, setDetailLatestLoading] = useState(false);
  const [detailLatestError, setDetailLatestError] = useState(false);
  const [detailLatestRevision, setDetailLatestRevision] = useState(0);
  const detailWindowRef = useRef<TimelineWindow>(emptyTimelineWindow());
  const detailLatestBusyRef = useRef(false);
  const detailTimelineOpRef = useRef(0);
  const detailOlderLoadingRef = useRef<number | null>(null);
  const detailSkipInitialFetchRef = useRef(false);
  const [detailCatchupRevision, setDetailCatchupRevision] = useState(0);

  const historyLimitRef = useRef(historyLimit);
  const confirmedHistoryLimitRef = useRef(historyLimit);
  const tabRef = useRef(tab);
  tabRef.current = tab;
  const mountedRef = useRef(true);
  const focusControllerRef = useRef<ReturnType<typeof createTaskFocusController> | null>(null);
  const focusController =
    focusControllerRef.current ??
    (focusControllerRef.current = createTaskFocusController({
      isAlive: () => mountedRef.current,
    }));
  const confirmFocusControllerRef = useRef<ReturnType<typeof createTaskFocusController> | null>(
    null,
  );
  const confirmFocusController =
    confirmFocusControllerRef.current ??
    (confirmFocusControllerRef.current = createTaskFocusController({
      isAlive: () => mountedRef.current,
    }));
  const confirmFocusOwnedRef = useRef(false);
  const actionLocks = useRef(new Set<string>());
  const userNavSeqRef = useRef(0);
  const revealSeqRef = useRef(0);
  const loadingMoreRef = useRef(false);
  const loadErrorShown = useRef(false);
  const loadSeq = useRef(0);
  const appliedLoadSeq = useRef(0);
  const settledLoadSeq = useRef(0);
  const hasCenterRef = useRef(false);
  const staleRef = useRef(stale);
  const viewsUnavailableRef = useRef(viewsUnavailable);
  const autoMergeUnavailableRef = useRef(autoMergeUnavailable);
  const windowVisibleRef = useRef(true);
  const autoMergeRefreshRef = useRef<ReturnType<typeof createAutoMergeRefresh> | null>(null);
  const centerRef = useRef(center);
  const viewsRef = useRef(views);
  const filtersRef = useRef(filters);
  const appliedRunsRef = useRef<RunView[]>([]);
  const startingHandoffRef = useRef(createStartingHandoffMemory());
  // 所有选中项入口都同步更新 ref，供确认快照的纯转移与异步详情请求读取。
  const selectedIdRef = useRef<string | null>(selectedId);
  const lastRoomsFetchAtRef = useRef<number | null>(null);
  const roomsRestorePendingRef = useRef(true);
  const visibilityEpochRef = useRef(0);
  const reloadForRestoredViewsRef = useRef<(() => void) | null>(null);
  const revealTimerRef = useRef<number | null>(null);
  const revealResolveRef = useRef<(() => void) | null>(null);
  centerRef.current = center;
  viewsRef.current = views;
  filtersRef.current = filters;
  staleRef.current = stale;
  viewsUnavailableRef.current = viewsUnavailable;
  autoMergeUnavailableRef.current = autoMergeUnavailable;

  const cancelTaskFocusReturn = useCallback(() => {
    focusController.cancelReturn();
    confirmFocusController.cancelReturn();
  }, [focusController, confirmFocusController]);

  const closeConfirmRequest = useCallback(() => {
    const searchTrigger = document.querySelector<HTMLElement>(".tasks-top-actions button");
    confirmFocusController.close(true, { tab: tabRef.current, searchTrigger });
    setConfirmRequest(null);
  }, [confirmFocusController]);

  const armListConfirmFocus = (runId: string, source?: TaskListFocusSource) => {
    confirmFocusOwnedRef.current = Boolean(source);
    if (source) {
      focusController.cancelReturn();
      confirmFocusController.begin(
        source.drawer
          ? createTaskDrawerFocusOrigin(runId, source.trigger ?? null)
          : createTaskListFocusOrigin(runId, source),
      );
    } else {
      confirmFocusController.cancelReturn();
    }
  };

  // 统一关闭清理：清空来源焦点记录、定位事件、开录衔接记忆与待执行焦点回调；
  // 仅任务自动消失/手动关闭时按入口归还焦点，主动筛选关闭不抢控件焦点。
  const clearRunSelection = useCallback(
    (returnFocus: boolean) => {
      selectedIdRef.current = null;
      setSelectedId(null);
      setLocatedEventId(undefined);
      startingHandoffRef.current = createStartingHandoffMemory();
      const searchTrigger = document.querySelector<HTMLElement>(".tasks-top-actions button");
      focusController.close(returnFocus, { tab: tabRef.current, searchTrigger });
    },
    [focusController],
  );

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (revealTimerRef.current !== null) window.clearTimeout(revealTimerRef.current);
      revealTimerRef.current = null;
      revealResolveRef.current?.();
      revealResolveRef.current = null;
      focusController.dispose();
      confirmFocusController.dispose();
    };
  }, [focusController, confirmFocusController]);

  // 窗口/文档隐藏后恢复可见时，下一次快照必须补齐房间快照，避免复用隐藏前的本地视图。
  useEffect(() => {
    if (typeof document === "undefined") return;
    const onVisibilityChange = () => {
      if (document.hidden) {
        visibilityEpochRef.current += 1;
        roomsRestorePendingRef.current = true;
      }
    };
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => document.removeEventListener("visibilitychange", onVisibilityChange);
  }, []);

  // 同会话重试锁保存在模块级；重新进入任务页时同步在途重试键并随终态释放。
  useEffect(
    () =>
      subscribeRetryGuards(() => {
        if (!mountedRef.current) return;
        setBusyKeys((current) => {
          const next = new Set(
            [...current].filter(
              (key) => !key.startsWith("retry:") && !key.startsWith("retry-session:"),
            ),
          );
          for (const key of activeRetryBusyKeys()) next.add(key);
          if (next.size === current.size && [...next].every((key) => current.has(key))) {
            return current;
          }
          return next;
        });
      }),
    [],
  );

  useEffect(() => {
    if (!seed) return;
    setSeedRoom(seed.roomId);
    setSeededView(true);
    recordingsReturnRef.current = null;
    setFilters({ ...DEFAULT_FILTERS, roomId: seed.roomId });
    setTab("running");
    onSeedApplied?.();
    // 只响应新的跳转请求，避免 onSeedApplied 每次渲染换引用导致循环。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [seed?.nonce]);

  useEffect(() => {
    if (!seedRoom || !loaded || loadFailed) return;
    setTab(pickSeedTab(center, seedRoom, allAutoMergeTodos));
    setSeedRoom(null);
  }, [seedRoom, loaded, loadFailed, center, allAutoMergeTodos]);

  useEffect(() => {
    rememberTasksViewIfActive(!seededView, {
      tab,
      filters,
      sorts,
      historyLimit,
      recordingsReturn: recordingsReturnRef.current,
    });
  }, [seededView, tab, filters, sorts, historyLimit]);

  const performLoad = useCallback(
    async (limit: number, kind: TaskLoadKind = "poll"): Promise<LoadResult> => {
      if (!isTauri()) {
        // 非 Tauri 预览不展示任何假零或空数据。
        setUnsupported(true);
        return { ok: false, stale: false };
      }
      if (!mountedRef.current) return { ok: false, stale: true };
      // 轮询可能跑得比查询快。先展示已完成的快照，只拒绝比已展示结果旧的响应。
      const seq = ++loadSeq.current;
      const isWindowHidden = () =>
        (typeof document !== "undefined" && document.hidden) || !windowVisibleRef.current;
      const startedVisible = !isWindowHidden();
      const visibilityEpochAtStart = visibilityEpochRef.current;
      try {
        const roomsPrefetch = shouldFetchRoomViews({
          kind,
          viewsLoaded: !viewsUnavailableRef.current,
          center: centerRef.current,
          lastRoomsFetchAt: lastRoomsFetchAtRef.current,
          now: Date.now(),
          visibilityRestored: roomsRestorePendingRef.current,
        });
        let centerResult: PromiseSettledResult<TaskCenter>;
        let mergeResult: PromiseSettledResult<AutoMergeItem[]>;
        let roomsResult: PromiseSettledResult<RoomView[]> | "skipped";
        if (roomsPrefetch) {
          const [centerSettled, roomsSettled, mergeSettled] = await Promise.allSettled([
            taskCenter(limit),
            roomsList(),
            autoMergeItems(),
          ]);
          centerResult = centerSettled;
          roomsResult = roomsSettled;
          mergeResult = mergeSettled;
        } else {
          // 空闲轮询不重复拉全量房间：先看本次任务中心是否出现录制活动，
          // 出现则在同一拍内补读房间快照，保证停录/录制状态不延迟。
          // 等待期间离开/过期/隐藏由共享助手守卫，不会追加 roomsList 请求。
          const idle = await fetchIdleTaskPageData({
            fetchCenter: () => taskCenter(limit),
            fetchMerge: () => autoMergeItems(),
            fetchRooms: roomsList,
            isMounted: () => mountedRef.current,
            isStale: () => seq <= appliedLoadSeq.current,
            isHidden: isWindowHidden,
            shouldFetchRooms: (freshCenter) =>
              shouldFetchRoomViews({
                kind: "poll",
                viewsLoaded: !viewsUnavailableRef.current,
                center: freshCenter,
                lastRoomsFetchAt: lastRoomsFetchAtRef.current,
                now: Date.now(),
                visibilityRestored: roomsRestorePendingRef.current,
              }),
          });
          if (idle.stale) return { ok: false, stale: true };
          centerResult = idle.centerResult;
          mergeResult = idle.mergeResult;
          roomsResult = idle.roomsResult;
        }
        if (!mountedRef.current || seq <= appliedLoadSeq.current) {
          return { ok: false, stale: true };
        }
        appliedLoadSeq.current = seq;
        let centerOk = false;
        let partial = false;
        let appliedCenter: TaskCenter | undefined;
        if (centerResult.status === "fulfilled") {
          const next = centerResult.value;
          centerOk = true;
          appliedCenter = next;
          hasCenterRef.current = true;
          centerRef.current = next;
          setCenter(next);
          setCenterLoaded(true);
          // 排队/刷新按更大分页上限成功后，不能因先前“加载更多”失败回滚而停在旧上限。
          const appliedLimit = Math.min(HISTORY_MAX, Math.max(HISTORY_PAGE, limit));
          if (appliedLimit > confirmedHistoryLimitRef.current) {
            confirmedHistoryLimitRef.current = appliedLimit;
          }
          if (appliedLimit > historyLimitRef.current) {
            historyLimitRef.current = appliedLimit;
            setHistoryLimit(appliedLimit);
          }
          const nextRuns = allLocationRuns(next);
          const previousRuns = appliedRunsRef.current;
          appliedRunsRef.current = nextRuns;
          // 确认快照的唯一入口先做纯转移并同步更新记忆/选中项，不在 React 更新器里写外部状态。
          const previousSelection = selectedIdRef.current;
          const transition = transitionSelection(
            previousSelection,
            nextRuns,
            previousRuns,
            startingHandoffRef.current,
          );
          startingHandoffRef.current = transition.memory;
          selectedIdRef.current = transition.selectedId;
          if (transition.selectedId !== previousSelection) {
            focusController.updateSelection(previousSelection, transition.selectedId);
            confirmFocusController.updateSelection(previousSelection, transition.selectedId);
            setSelectedId(transition.selectedId);
          }
          setLoadFailed(false);
          staleRef.current = false;
          setStale(false);
          loadErrorShown.current = false;
        } else {
          partial = true;
          if (!hasCenterRef.current) {
            setLoadFailed(true);
          } else {
            // 保留上一份快照时间并标记过期，由界面禁用依赖旧状态的操作。
            staleRef.current = true;
            setStale(true);
          }
          if (!loadErrorShown.current) {
            loadErrorShown.current = true;
            if (!isProxyError(centerResult.reason)) notify.error(centerResult.reason);
          }
        }
        if (roomsResult === "skipped") {
          // 保留上一份有效房间快照；没有读取动作就不产生部分失败提示。
        } else if (roomsResult.status === "fulfilled") {
          const nextViews = Object.fromEntries(
            roomsResult.value.map((view) => [view.room.id, view]),
          );
          viewsRef.current = nextViews;
          viewsUnavailableRef.current = false;
          lastRoomsFetchAtRef.current = Date.now();
          if (
            canSettleRoomViewsRestore({
              startedVisible,
              startEpoch: visibilityEpochAtStart,
              currentEpoch: visibilityEpochRef.current,
              hiddenNow: isWindowHidden(),
            })
          ) {
            roomsRestorePendingRef.current = false;
          } else if (roomsRestorePendingRef.current && !isWindowHidden()) {
            // 隐藏前发起的请求在恢复可见后才完成：保留恢复标记并排队一次单飞刷新，
            // 立即补新快照，而不是等下一拍轮询。
            reloadForRestoredViewsRef.current?.();
          }
          setViews(nextViews);
          setViewsUnavailable(false);
        } else {
          partial = true;
          // 不保留旧房间快照，避免用过期会话提供停录等操作。
          viewsRef.current = EMPTY_VIEWS;
          viewsUnavailableRef.current = true;
          setViews(EMPTY_VIEWS);
          setViewsUnavailable(true);
        }
        if (mergeResult.status === "fulfilled") {
          autoMergeUnavailableRef.current = false;
          setAutoMergeTodos(mergeResult.value);
          setAutoMergeUnavailable(false);
        } else {
          partial = true;
          // 不把旧自动合并待办冒充当前，也不当作 0 条。
          autoMergeUnavailableRef.current = true;
          setAutoMergeTodos([]);
          setAutoMergeUnavailable(true);
        }
        const superseded = seq < loadSeq.current;
        return centerOk && appliedCenter
          ? { ok: true, stale: false, partial, center: appliedCenter }
          : { ok: false, stale: superseded, partial };
      } catch (err) {
        if (!mountedRef.current || seq <= appliedLoadSeq.current) {
          return { ok: false, stale: true };
        }
        if (!loadErrorShown.current) {
          loadErrorShown.current = true;
          if (!isProxyError(err)) notify.error(err);
        }
        if (!hasCenterRef.current) setLoadFailed(true);
        else {
          staleRef.current = true;
          setStale(true);
        }
        return { ok: false, stale: seq < loadSeq.current };
      } finally {
        if (mountedRef.current && seq > settledLoadSeq.current) {
          settledLoadSeq.current = seq;
          setLoaded(true);
        }
      }
    },
    [notify, focusController],
  );

  // 手动刷新、事件刷新、轮询、首载与分页共用单飞调度：在途请求不重叠，
  // 后续刷新/更大分页上限合并到唯一排队请求，StrictMode 重复首载共享同一请求。
  const performLoadRef = useRef(performLoad);
  performLoadRef.current = performLoad;
  const loadSchedulerRef = useRef<ReturnType<typeof createTaskLoadScheduler<LoadResult>> | null>(
    null,
  );
  if (!loadSchedulerRef.current) {
    loadSchedulerRef.current = createTaskLoadScheduler<LoadResult>({
      run: (limit, kind) => {
        if (!mountedRef.current) return Promise.resolve({ ok: false, stale: true });
        return performLoadRef.current(limit, kind);
      },
    });
  }
  const load = useCallback(
    (limit?: number, kind: TaskLoadKind = "poll"): Promise<LoadResult> => {
      const targetLimit = limit ?? historyLimitRef.current;
      return loadSchedulerRef.current!.load(targetLimit, kind);
    },
    [],
  );
  reloadForRestoredViewsRef.current = () => {
    if (!mountedRef.current) return;
    void load(undefined, "refresh");
  };

  useEffect(() => {
    void load(undefined, "initial");
    if (!isTauri()) return;
    const stopPolling = pollWhileVisible(load, 2000, onWindowVisibility);
    return () => stopPolling();
  }, [load]);

  // 自动合并事件只在前台合并成一次刷新；后台不反复补刷，回到前台由可见性轮询刷新。
  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    let offEvent: (() => void) | undefined;
    let offVisibility: (() => void) | undefined;
    windowVisibleRef.current = true;
    const refresher = createAutoMergeRefresh(
      () => {
        if (!disposed) void load(undefined, "event");
      },
      {
        isBackground: () => document.hidden || !windowVisibleRef.current,
        timers: {
          setTimeout: (handler, ms) => window.setTimeout(handler, ms),
          clearTimeout: (handle) => window.clearTimeout(handle),
        },
      },
    );
    autoMergeRefreshRef.current = refresher;
    const offRefresh = subscribeAutoMergeRefresh(() => {
      if (!disposed) refresher.triggerNow();
    });
    void onWindowVisibility((visible) => {
      if (disposed) return;
      windowVisibleRef.current = visible;
      if (!visible) {
        visibilityEpochRef.current += 1;
        roomsRestorePendingRef.current = true;
      }
      refresher.setBackground(!visible);
    })
      .then((off) => {
        if (disposed) off();
        else offVisibility = off;
      })
      .catch(() => undefined);
    void onAutoMergeChanged(() => {
      if (!disposed) refresher.trigger();
    })
      .then((off) => {
        if (disposed) off();
        else offEvent = off;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      offRefresh();
      if (autoMergeRefreshRef.current === refresher) autoMergeRefreshRef.current = null;
      refresher.dispose();
      offEvent?.();
      offVisibility?.();
    };
  }, [load]);

  const refreshAutoMerge = useCallback(() => {
    cancelTaskFocusReturn();
    const current = autoMergeRefreshRef.current;
    if (current) current.triggerNow();
    else void load(undefined, "refresh");
  }, [load, cancelTaskFocusReturn]);

  const loadMore = useCallback(async () => {
    if (loadingMoreRef.current) return;
    cancelTaskFocusReturn();
    endSeededView();
    const previous = historyLimitRef.current;
    const next = Math.min(previous + HISTORY_PAGE, HISTORY_MAX);
    if (next <= previous) return;
    historyLimitRef.current = next;
    setHistoryLimit(next);
    setLoadingMore(true);
    loadingMoreRef.current = true;
    try {
      const result = await load(next, "more");
      if (!result.ok && !result.stale) {
        const rollback = historyLimitAfterLoadFailure({
          previous,
          requested: next,
          current: historyLimitRef.current,
          confirmed: confirmedHistoryLimitRef.current,
        });
        if (historyLimitRef.current !== rollback) {
          historyLimitRef.current = rollback;
          setHistoryLimit(rollback);
        }
      }
    } finally {
      loadingMoreRef.current = false;
      if (mountedRef.current) setLoadingMore(false);
    }
  }, [endSeededView, load, cancelTaskFocusReturn]);

  const platformLabel = useCallback(
    (platform: string) =>
      fallbackPlatformLabel(platform, platformName(t, platform)),
    [t],
  );

  const openSettingsFromTasks = useCallback(
    (page: "account" | "storage" | "system", platform?: string | null) => {
      if (page === "account" && platform) {
        const valid = normalizePlatformFilter(platform, centerRef.current);
        onOpenSettings?.(page, valid ?? undefined);
        return;
      }
      onOpenSettings?.(page);
    },
    [onOpenSettings],
  );

  const allRuns = useMemo(() => allLocationRuns(center), [center]);
  const selected = useMemo(
    () => allRuns.find((run) => run.id === selectedId) ?? null,
    [allRuns, selectedId],
  );
  const platformIds = useMemo(() => knownPlatformIds(center), [center]);
  const currentViews = viewsUnavailable ? EMPTY_VIEWS : views;

  useEffect(() => {
    if (!centerLoaded) return;
    setFilters((current) => {
      if (current.platform && !platformIds.includes(current.platform)) {
        return { ...current, platform: null, recordingsOnly: false };
      }
      return current;
    });
  }, [centerLoaded, platformIds]);

  // 筛选项变化或任务从刷新快照消失后统一关闭：清空平台返回引用/定位/待执行回调；
  // 任务消失时归还平台焦点，用户主动换筛选导致不匹配时不抢控件焦点。
  useEffect(() => {
    const reason = selectionAutoCloseReason(
      selectedId,
      selected !== null,
      filters,
      selected?.room,
    );
    if (!reason) return;
    clearRunSelection(selectionAutoCloseReturnsPlatformFocus(reason));
  }, [filters.platform, filters.roomId, selected, selectedId, clearRunSelection]);

  // 仅打开的详情抽屉按需加载录制报告；关闭详情或切去其他页签时不拉取、不订阅。
  const reportTargetRuns = useMemo(() => (selected ? [selected] : []), [selected]);
  const recordingByRunId = useMemo(() => {
    const map: Record<string, RecordingInfo | null> = {};
    for (const run of reportTargetRuns) map[run.id] = recordingForRun(run, currentViews);
    return map;
  }, [reportTargetRuns, currentViews]);
  const reportIds = useMemo(
    () => reportTargetRuns.map((run) => reportIdForRun(run, recordingByRunId[run.id])),
    [reportTargetRuns, recordingByRunId],
  );
  const expandReportEventIds = useCallback(
    (changedId: string) => expandTaskReportChangedIds(changedId, reportTargetRuns, recordingByRunId),
    [reportTargetRuns, recordingByRunId],
  );
  const reportsById = useRecordingReports(reportIds, {
    enabled: selected != null,
    expandChangedIds: expandReportEventIds,
  });

  // 时间线按需读取：首屏不再携带上千场的事件。抽屉打开时先取最近 200 条，
  // 之后只有运行中的 Run 每 5 秒刷新；已结束的 Run 只取一次，避免无意义轮询。
  // 大量新事件按有界分页追赶，内存只保留最新窗口；更早历史仍可继续加载，
  // 用户手动查看更早历史时暂停自动追加，避免定时轮询顶走刚查看的旧事件。
  const lastDetailRun = useRef<string | null>(null);
  const detailScope = useRef(0);
  const detailActive = selected ? ACTIVE_RUN_STATES.has(selected.state) : false;
  const detailPolling = shouldPollTimelineWindow(
    detailHistoryPinned,
    detailActive,
    detailHasNewer,
  );
  const replaceDetailEvents = useCallback((next: TaskEvent[]) => {
    setDetailEvents(next);
  }, []);
  useLayoutEffect(() => () => { detailScope.current += 1; }, [selectedId]);
  useEffect(() => {
    if (!selectedId || !isTauri()) {
      lastDetailRun.current = null;
      detailWindowRef.current = emptyTimelineWindow();
      detailTimelineOpRef.current += 1;
      detailLatestBusyRef.current = false;
      detailOlderLoadingRef.current = null;
      detailSkipInitialFetchRef.current = false;
      replaceDetailEvents([]);
      setDetailEventsHasMore(false);
      setDetailEventsLoading(false);
      setDetailEventsLoadingMore(false);
      setDetailEventsError(false);
      setDetailHasNewer(false);
      setDetailHistoryPinned(false);
      setDetailLatestLoading(false);
      setDetailLatestError(false);
      return;
    }
    const runId = selectedId;
    let cancelled = false;
    let followUp: number | undefined;
    const isNewRun = lastDetailRun.current !== runId;
    lastDetailRun.current = runId;
    if (isNewRun) {
      detailWindowRef.current = emptyTimelineWindow();
      detailTimelineOpRef.current += 1;
      detailLatestBusyRef.current = false;
      detailOlderLoadingRef.current = null;
      detailSkipInitialFetchRef.current = false;
      replaceDetailEvents([]);
      setDetailEventsHasMore(false);
      setDetailEventsLoading(true);
      setDetailEventsLoadingMore(false);
      setDetailEventsError(false);
      setDetailHasNewer(false);
      setDetailHistoryPinned(false);
      setDetailLatestLoading(false);
      setDetailLatestError(false);
    }
    if (detailHistoryPinned) {
      return () => {
        cancelled = true;
      };
    }
    let fetching = false;
    function applyLatest(incoming: TaskEvent[], after: number) {
      const merged = appendTimelineWindow(detailWindowRef.current, incoming, after);
      detailWindowRef.current = merged.window;
      replaceDetailEvents(merged.window.events);
      if (merged.droppedOlder) setDetailEventsHasMore(true);
    }
    function scheduleFollowUp() {
      if (cancelled || followUp !== undefined) return;
      followUp = window.setTimeout(() => {
        followUp = undefined;
        if (cancelled || detailWindowRef.current.pinnedOlder) return;
        if (document.hidden || !windowVisibleRef.current) return;
        void fetchLatest();
      }, 50);
    }
    async function fetchLatest() {
      if (fetching) return;
      // 加载更早页或手动回到最新在途时不重复发追赶请求；操作序号变化后旧回包也直接忽略。
      if (detailLatestBusyRef.current || detailOlderLoadingRef.current !== null) return;
      const op = detailTimelineOpRef.current;
      const isCurrent = () =>
        !cancelled &&
        detailTimelineOpRef.current === op &&
        detailOlderLoadingRef.current === null;
      fetching = true;
      try {
        if (detailWindowRef.current.pinnedOlder) return;
        if (detailWindowRef.current.after === null) {
          const page = await taskRunEvents(runId, undefined, EVENT_PAGE);
          if (!isCurrent()) return;
          const next = initialTimelineWindow(page);
          detailWindowRef.current = next;
          replaceDetailEvents(next.events);
          setDetailEventsHasMore(next.hasOlder);
          setDetailHasNewer(false);
          setDetailHistoryPinned(next.pinnedOlder);
        } else {
          let after = detailWindowRef.current.after;
          const collected: TaskEvent[] = [];
          let hasNewer = false;
          let failure: unknown;
          let failed = false;
          try {
            for (let index = 0; index < TIMELINE_CATCHUP_PAGE_LIMIT; index += 1) {
              const page = await taskRunEvents(runId, undefined, EVENT_PAGE, after);
              if (!isCurrent()) return;
              const last = page.events.at(-1);
              if (!last) {
                hasNewer = false;
                break;
              }
              after = last.id;
              collected.push(...page.events);
              if (!page.hasMore) {
                hasNewer = false;
                break;
              }
              hasNewer = index === TIMELINE_CATCHUP_PAGE_LIMIT - 1;
            }
          } catch (err) {
            failed = true;
            failure = err;
          } finally {
            if (isCurrent() && collected.length > 0) applyLatest(collected, after);
          }
          if (!isCurrent()) return;
          if (detailWindowRef.current.pinnedOlder) {
            setDetailHistoryPinned(true);
            return;
          }
          if (failed) {
            setDetailEventsError(true);
            if (collected.length > 0) setDetailHasNewer(true);
            throw failure;
          }
          setDetailHasNewer(hasNewer);
          if (hasNewer) scheduleFollowUp();
        }
        if (isCurrent()) setDetailEventsError(false);
      } catch {
        if (isCurrent()) setDetailEventsError(true);
      } finally {
        fetching = false;
        if (!cancelled) setDetailEventsLoading(false);
      }
    }
    // 延后到微任务再发首个详情读取：StrictMode 的 setup→cleanup→setup 中
    // 第一次调度会被取消，只发出一次 IPC，不产生重复首载读请求。
    // 手动“回到最新”刚取完同一最新页时，跳过紧随其后的重复初始追赶。
    queueMicrotask(() => {
      if (initialDetailFetchDecision(cancelled, detailSkipInitialFetchRef)) {
        void fetchLatest();
      }
    });
    if (!detailPolling) {
      return () => {
        cancelled = true;
        if (followUp !== undefined) window.clearTimeout(followUp);
      };
    }
    const stopPolling = pollWhileVisible(fetchLatest, 5_000, onWindowVisibility);
    return () => {
      cancelled = true;
      if (followUp !== undefined) window.clearTimeout(followUp);
      stopPolling();
    };
  }, [
    selectedId,
    detailPolling,
    detailHistoryPinned,
    detailCatchupRevision,
    replaceDetailEvents,
  ]);

  const loadEarlierDetailEvents = async (): Promise<boolean> => {
    const oldest = detailWindowRef.current.before;
    const runId = selectedId;
    if (!runId || !oldest || detailEventsLoadingMore || detailLatestBusyRef.current) return false;
    const scope = detailScope.current;
    const op = ++detailTimelineOpRef.current;
    detailOlderLoadingRef.current = op;
    const isCurrentRun = () => selectedIdRef.current === runId && detailScope.current === scope;
    const isCurrent = () =>
      isCurrentRun() &&
      detailTimelineOpRef.current === op &&
      detailOlderLoadingRef.current === op;
    setDetailEventsLoadingMore(true);
    try {
      let page = await taskRunEvents(runId, { at: oldest.at, id: oldest.id }, EVENT_PAGE);
      if (!isCurrent()) return false;
      // 在途期间窗口若仍被推进，按当前首项边界重取，绝不把更早页拼到已淘汰的窗口上形成缺口。
      const currentBefore = detailWindowRef.current.before;
      if (currentBefore && currentBefore.id !== oldest.id) {
        page = await taskRunEvents(runId, { at: currentBefore.at, id: currentBefore.id }, EVENT_PAGE);
        if (!isCurrent()) return false;
      }
      const result = prependTimelineWindow(detailWindowRef.current, page);
      detailWindowRef.current = result.window;
      replaceDetailEvents(result.window.events);
      setDetailEventsHasMore(result.window.hasOlder);
      if (result.window.pinnedOlder) setDetailHistoryPinned(true);
      setDetailEventsError(false);
      return result.added;
    } catch {
      if (isCurrent()) {
        setDetailEventsError(true);
        // 旧页失败后恢复自动追赶（沿用原游标，不丢在途期间到达的新事件）。
        if (!detailWindowRef.current.pinnedOlder) {
          setDetailCatchupRevision((value) => value + 1);
        }
      }
      return false;
    } finally {
      if (detailOlderLoadingRef.current === op) detailOlderLoadingRef.current = null;
      if (isCurrentRun() && detailTimelineOpRef.current === op) {
        setDetailEventsLoadingMore(false);
      }
    }
  };

  // 从暂停自动追加的更早历史回到最新：重取最新一页、恢复轮询并把界面定位到最新。
  // 用 Run/作用域/操作序号三重校验，离页、切场次或被新操作取代后的迟到回包不回写；
  // 失败时仅置错误标记，保留当前历史与窗口，按钮仍可重试。
  const loadLatestDetailEvents = async (): Promise<boolean> => {
    const runId = selectedId;
    if (!runId || detailLatestBusyRef.current) return false;
    const scope = detailScope.current;
    const op = ++detailTimelineOpRef.current;
    detailOlderLoadingRef.current = null;
    detailLatestBusyRef.current = true;
    const isCurrentRun = () => selectedIdRef.current === runId && detailScope.current === scope;
    const isCurrent = () => isCurrentRun() && detailTimelineOpRef.current === op;
    setDetailLatestLoading(true);
    setDetailLatestError(false);
    setDetailEventsLoadingMore(false);
    try {
      const page = await taskRunEvents(runId, undefined, EVENT_PAGE);
      if (!isCurrent()) return false;
      const wasPinned = detailWindowRef.current.pinnedOlder;
      const next = initialTimelineWindow(page);
      if (wasPinned) detailSkipInitialFetchRef.current = true;
      detailWindowRef.current = next;
      replaceDetailEvents(next.events);
      setDetailEventsHasMore(next.hasOlder);
      setDetailHistoryPinned(false);
      setDetailHasNewer(false);
      setDetailEventsError(false);
      setDetailLatestError(false);
      setDetailEventsLoading(false);
      setDetailLatestRevision((value) => value + 1);
      return true;
    } catch {
      if (isCurrent()) setDetailLatestError(true);
      return false;
    } finally {
      if (detailLatestBusyRef.current && detailTimelineOpRef.current === op) {
        detailLatestBusyRef.current = false;
        if (isCurrentRun()) setDetailLatestLoading(false);
      }
    }
  };

  const refresh = async () => {
    cancelTaskFocusReturn();
    const result = await load(undefined, "refresh");
    if (result.ok && !result.partial) notify.success(t("tasks.refreshed"));
  };

  const changeFilters = useCallback(
    (rawPatch: Partial<ListFilters>) => {
      const patch: Partial<ListFilters> = { ...rawPatch };
      if ("platform" in patch) {
        if (patch.platform) {
          const valid = normalizePlatformFilter(patch.platform, centerRef.current);
          if (!valid) return;
          patch.platform = valid;
        } else {
          patch.platform = null;
        }
        // 工具条切换平台按普通平台筛选处理，不再保留“仅看实际录制”。
        patch.recordingsOnly = false;
        recordingsReturnRef.current = null;
      }
      endSeededView();
      cancelTaskFocusReturn();
      userNavSeqRef.current += 1;
      setFilters((current) => ({ ...current, ...patch }));
    },
    [endSeededView, cancelTaskFocusReturn],
  );

  const changeTab = useCallback(
    (nextTab: TaskTab) => {
      endSeededView();
      cancelTaskFocusReturn();
      userNavSeqRef.current += 1;
      recordingsReturnRef.current = null;
      setTab(nextTab);
      setFilters((current) => ({
        ...current,
        kind: "all",
        result: "all",
        recordingsOnly: false,
      }));
    },
    [endSeededView, cancelTaskFocusReturn],
  );

  const clearFilters = useCallback(() => {
    endSeededView();
    cancelTaskFocusReturn();
    userNavSeqRef.current += 1;
    recordingsReturnRef.current = null;
    setFilters((current) => ({
      ...current,
      query: "",
      platform: null,
      roomId: null,
      kind: "all",
      result: "all",
      recordingsOnly: false,
    }));
  }, [endSeededView, cancelTaskFocusReturn]);

  const showPlatformRecordings = useCallback(
    (platform: string) => {
      const valid = normalizePlatformFilter(platform, centerRef.current);
      if (!valid) return;
      endSeededView();
      cancelTaskFocusReturn();
      userNavSeqRef.current += 1;
      if (!filtersRef.current.recordingsOnly) {
        recordingsReturnRef.current = {
          tab,
          filters: { ...filtersRef.current },
        };
      }
      setTab("running");
      setFilters(showRecordingsFilters(valid));
    },
    [endSeededView, tab, cancelTaskFocusReturn],
  );

  const exitRecordingsOnly = useCallback(() => {
    endSeededView();
    cancelTaskFocusReturn();
    userNavSeqRef.current += 1;
    const previous = recordingsReturnRef.current;
    recordingsReturnRef.current = null;
    if (previous) {
      setTab(previous.tab);
      setFilters({ ...previous.filters, recordingsOnly: false });
      return;
    }
    setFilters((current) => ({ ...current, recordingsOnly: false }));
  }, [endSeededView, cancelTaskFocusReturn]);

  const showRecentFailures = useCallback(() => {
    endSeededView();
    cancelTaskFocusReturn();
    userNavSeqRef.current += 1;
    recordingsReturnRef.current = null;
    setTab("history");
    setFilters((current) => ({
      ...current,
      query: "",
      kind: "all",
      result: "recentFailed",
      recordingsOnly: false,
    }));
  }, [endSeededView, cancelTaskFocusReturn]);

  const selectPlatformFilter = useCallback(
    (next: string | null) => {
      recordingsReturnRef.current = null;
      if (!next) {
        endSeededView();
        cancelTaskFocusReturn();
        userNavSeqRef.current += 1;
        setFilters((current) => ({
          ...current,
          platform: null,
          recordingsOnly: false,
        }));
        return;
      }
      const valid = normalizePlatformFilter(next, centerRef.current);
      if (!valid) return;
      endSeededView();
      cancelTaskFocusReturn();
      userNavSeqRef.current += 1;
      setFilters((current) => ({
        ...current,
        platform: valid,
        recordingsOnly: false,
      }));
    },
    [endSeededView, cancelTaskFocusReturn],
  );

  const handleSortChange = useCallback(
    (targetTab: TaskTab, key: string) => {
      endSeededView();
      cancelTaskFocusReturn();
      setSorts((current) => ({
        ...current,
        [targetTab]: nextSort(current[targetTab], key),
      }));
    },
    [endSeededView, cancelTaskFocusReturn],
  );

  const openRun = useCallback(
    (runId: string, source?: TaskListFocusSource) => {
      userNavSeqRef.current += 1;
      confirmFocusController.cancelReturn();
      focusController.begin(createTaskListFocusOrigin(runId, source));
      startingHandoffRef.current = createStartingHandoffMemory();
      setDetailTab("overview");
      setLocatedEventId(undefined);
      selectedIdRef.current = runId;
      setSelectedId(runId);
    },
    [focusController, confirmFocusController],
  );

  const openRunFromPlatform = useCallback(
    (runId: string) => {
      const centerNow = centerRef.current;
      const run = findRunInCenter(centerNow, runId);
      userNavSeqRef.current += 1;
      confirmFocusController.cancelReturn();
      focusController.begin({
        entry: "platform",
        platform: run?.room?.platform ?? null,
        initialRunId: runId,
        runId,
        incidentId: null,
        source: null,
      });
      startingHandoffRef.current = createStartingHandoffMemory();
      recordingsReturnRef.current = null;
      if (run) {
        const route = revealRouteForRun(run, centerNow);
        setFilters((current) => ({
          ...current,
          query: "",
          kind: "all",
          result: route.result,
          recordingsOnly: false,
          platform:
            current.platform && run.room?.platform !== current.platform ? null : current.platform,
          roomId: current.roomId && run.room?.id !== current.roomId ? null : current.roomId,
        }));
        setTab(route.tab);
      }
      setDetailTab("overview");
      setLocatedEventId(undefined);
      selectedIdRef.current = runId;
      setSelectedId(runId);
    },
    [focusController, confirmFocusController],
  );

  const closeRunDrawer = useCallback(() => {
    clearRunSelection(true);
  }, [clearRunSelection]);

  const locateHit = useCallback(
    (hit: TaskEventHit) => {
      const centerNow = centerRef.current;
      const runs = allLocationRuns(centerNow);
      const run = findRunForHit(hit, runs);
      if (!run) {
        notify.warning(t("tasks.eventLocateMissing"));
        // 保留事件检索弹窗，事件行上的文件入口仍可继续使用。
        setSearchOpen(true);
        return;
      }
      const route = revealRouteForRun(run, centerNow);
      userNavSeqRef.current += 1;
      confirmFocusController.cancelReturn();
      focusController.begin({
        entry: "search",
        platform: null,
        initialRunId: run.id,
        runId: run.id,
        incidentId: null,
        source: null,
      });
      startingHandoffRef.current = createStartingHandoffMemory();
      recordingsReturnRef.current = null;
      setFilters((current) => ({
        ...current,
        query: "",
        kind: "all",
        result: route.result,
        recordingsOnly: false,
        platform:
          current.platform && run.room?.platform !== current.platform ? null : current.platform,
        roomId: current.roomId && run.room?.id !== current.roomId ? null : current.roomId,
      }));
      setTab(route.tab);
      setDetailTab("timeline");
      setLocatedEventId(hit.id);
      selectedIdRef.current = run.id;
      setSelectedId(run.id);
      setSearchOpen(false);
    },
    [notify, t, focusController, confirmFocusController],
  );

  const acquireActionLock = useCallback((key: string, visual: boolean): boolean => {
    if (actionLocks.current.has(key)) return false;
    actionLocks.current.add(key);
    if (visual) {
      setBusyKeys((current) => {
        const next = new Set(current);
        next.add(key);
        return next;
      });
    }
    return true;
  }, []);

  const releaseActionLock = useCallback((key: string, visual: boolean) => {
    actionLocks.current.delete(key);
    if (visual && mountedRef.current) {
      setBusyKeys((current) => {
        if (!current.has(key)) return current;
        const next = new Set(current);
        next.delete(key);
        return next;
      });
    }
  }, []);

  const isBusy = useCallback(
    (key: string) => stale || busyKeys.has(key),
    [busyKeys, stale],
  );

  const blockStaleAction = useCallback((): boolean => {
    if (!staleRef.current) return false;
    notify.warning(t("tasks.snapshotStaleAction"));
    return true;
  }, [notify, t]);

  const requestStop = (run: RunView, source?: TaskListFocusSource) => {
    if (blockStaleAction()) return;
    if (viewsUnavailableRef.current) {
      notify.warning(t("tasks.viewsUnavailableAction"));
      return;
    }
    const recording = recordingForRun(run, viewsRef.current);
    const roomId = run.room?.id;
    if (!recording || !roomId) return;
    const roomName = run.room?.hostName || run.room?.title || t("tasks.detailNoRoom");
    const spec = resolveRunMediaSpec(run, recording);
    const specText = spec ? mediaSpecLabel(spec) : "";
    const liveMs = Math.max(
      0,
      (recording.taskElapsedBaseMs ?? 0) + (recording.mediaDurationMs ?? 0),
    );
    const lines = [
      t("tasks.confirmStopSaveLine", {
        duration: formatDuration(Math.max(run.durationMs, liveMs)),
        size: formatBytes(run.bytes),
      }),
    ];
    if (specText && specText !== "—") {
      lines.push(t("tasks.confirmStopSpecLine", { spec: specText }));
    }
    armListConfirmFocus(run.id, source);
    setConfirmRequest({
      kind: "stop",
      runId: run.id,
      roomId,
      recordingSessionId: recording.sessionId,
      recordingTaskId: recordingTaskId(recording),
      host: roomName,
      title: run.room?.title ?? "—",
      platform: run.room?.platform ?? "",
      platformLabel: run.room?.platform ? platformLabel(run.room.platform) : "—",
      roomKey: run.room?.roomKey ?? "—",
      kindLabel: "",
      lines,
    });
  };

  const requestCancel = (run: RunView, task: TaskView, source?: TaskListFocusSource) => {
    if (blockStaleAction()) return;
    const mode = cancelModeOf(task);
    if (!mode || !isCancelableTask(task)) {
      notify.warning(t("tasks.confirmStale"));
      return;
    }
    const roomName = run.room?.hostName || run.room?.title || t("tasks.detailNoRoom");
    const kindLabel = taskKindLabel(t, task);
    const lines: string[] = [];
    const current = currentAutoPost(run);
    const autoPost = current?.task.id === task.id ? current : null;
    const clip = autoPost && clipOrdinal(t, task);
    if (clip) lines.push(clip);
    const spec = resolveRunMediaSpec(run, null);
    const specText = spec ? mediaSpecLabel(spec) : "";
    const specLabel = specText && specText !== "—" ? specText : "—";
    if (mode === "queue") {
      if (autoPost?.percent != null) lines.push(`${autoPost.percent}%`);
      const queuedAt = validQueuedAt(task.queuedAt);
      if (queuedAt == null) {
        lines.push(t("tasks.confirmQueueNoTimeLine", { kind: kindLabel }));
      } else {
        const now = centerRef.current.generatedAt || Math.floor(Date.now() / 1000);
        lines.push(
          t("tasks.confirmQueueLine", {
            kind: kindLabel,
            wait: formatElapsed(Math.max(0, now - queuedAt)),
          }),
        );
      }
    } else {
      const percent = autoPost ? autoPost.percent : progressOf(run);
      lines.push(
        percent != null
          ? t("tasks.confirmCancelLine", {
              percent: String(percent),
              spec: specLabel,
            })
          : t("tasks.confirmCancelLineNoProgress", { spec: specLabel }),
      );
    }
    armListConfirmFocus(run.id, source);
    setConfirmRequest({
      kind: "cancel",
      runId: run.id,
      taskId: task.id,
      sessionId: task.sessionId,
      taskKind: task.kind,
      mode,
      host: roomName,
      title: run.room?.title ?? "—",
      platform: run.room?.platform ?? "",
      platformLabel: run.room?.platform ? platformLabel(run.room.platform) : "—",
      roomKey: run.room?.roomKey ?? "—",
      kindLabel,
      lines,
    });
  };

  const requestRetry = (task: TaskView, run?: RunView, source?: TaskListFocusSource) => {
    if (blockStaleAction()) return;
    const owner =
      run ?? allRuns.find((item) => item.tasks.some((candidate) => candidate.id === task.id));
    if (!owner || !task.sessionId || !retryableTaskAllowed(owner, task)) {
      notify.warning(t("tasks.confirmStale"));
      return;
    }
    if (hasSessionRetry(task.id, task.sessionId)) {
      notify.warning(t("tasks.retryBusy"));
      return;
    }
    const language = i18n.resolvedLanguage ?? i18n.language;
    const roomName = owner.room?.hostName || owner.room?.title || t("tasks.detailNoRoom");
    const kindLabel = taskKindLabel(t, task);
    const actionLabel = t(retryActionLabelKey(task));
    const clipLabel = clipText(t, task);
    const retryAction =
      task.kind === "burn"
        ? "retry_burn"
        : task.kind === "finalize"
          ? "retry_finalize"
          : "retry_post";
    const failureDisplay = formatTaskFailureDisplay(
      task.message ? localizedTaskText(t, language, task.message) ?? task.message : null,
      {
        action: retryAction,
        retryAllowed: true,
        taskKind: task.kind,
        postMode: task.detail,
        hasRun: true,
        surface: "dialog",
      },
      taskMessageTranslator(t),
      language,
    );
    const publishedMeta =
      task.message && (task.kind === "burn" || task.kind === "post" || task.kind === "remux")
        ? parsePublishedUnregistered(task.message)
        : null;
    const isPublishedUnregistered = Boolean(
      publishedMeta && (publishedMeta.kind === "burn" || publishedMeta.kind === "post"),
    );
    const confirmLines = [failureDisplay.summary];
    if (!isPublishedUnregistered && failureDisplay.actionHint) {
      confirmLines.push(failureDisplay.actionHint);
    }
    armListConfirmFocus(owner.id, source);
    setConfirmRequest({
      kind: "retry",
      runId: owner.id,
      taskId: task.id,
      sessionId: task.sessionId,
      taskKind: task.kind,
      host: roomName,
      title: owner.room?.title ?? "—",
      platform: owner.room?.platform ?? "",
      platformLabel: owner.room?.platform ? platformLabel(owner.room.platform) : "—",
      roomKey: owner.room?.roomKey ?? "—",
      kindLabel,
      actionLabel,
      clipLabel,
      clipIndex: task.clipIndex,
      clipCount: task.clipCount,
      publishedUnregistered: isPublishedUnregistered,
      lines: confirmLines,
    });
  };

  const revealAfterRetry = async (
    runId: string,
    beforeRun: RunView,
    isPending: () => boolean,
  ) => {
    if (!mountedRef.current) return;
    const reveal = retryRevealState(filtersRef.current, beforeRun);
    const navToken = userNavSeqRef.current;
    const revealToken = ++revealSeqRef.current;
    const selectedAtStart = selectedIdRef.current;
    const tabAtStart = tabRef.current;
    const isCurrent = () =>
      mountedRef.current &&
      userNavSeqRef.current === navToken &&
      revealSeqRef.current === revealToken &&
      selectedIdRef.current === selectedAtStart &&
      tabRef.current === tabAtStart;
    if (!isCurrent()) return;
    let attempts = 0;
    for (;;) {
      const result = await load(undefined, "refresh");
      if (!isCurrent()) return;
      const freshCenter = result.ok && result.center ? result.center : centerRef.current;
      const fresh = findRunInCenter(freshCenter, runId);
      const decision = retryRevealDecision(fresh, isPending());
      if (decision === "stop") return;
      if (decision === "reveal" && fresh) {
        const route = revealRouteForRun(fresh, freshCenter);
        cancelTaskFocusReturn();
        recordingsReturnRef.current = null;
        setFilters(reveal.filters);
        setTab(route.tab);
        if (route.tab === "history" && route.result !== "all") {
          setFilters((current) => ({
            ...current,
            result: route.result,
            recordingsOnly: false,
          }));
        }
        return;
      }
      attempts += 1;
      if (attempts >= RETRY_REVEAL_MAX_ATTEMPTS) return;
      // 烧录预检等慢启动：任务尚未登记前留在当前页，等待期间继续守护导航/任务/页签。
      await new Promise<void>((resolve) => {
        let timer = 0;
        const finish = () => {
          if (timer) window.clearTimeout(timer);
          if (revealTimerRef.current === timer) revealTimerRef.current = null;
          if (revealResolveRef.current === finish) revealResolveRef.current = null;
          resolve();
        };
        timer = window.setTimeout(finish, RETRY_REVEAL_POLL_MS);
        revealTimerRef.current = timer;
        revealResolveRef.current = finish;
      });
      if (!isCurrent()) return;
    }
  };

  const runConfirmAction = async () => {
    const request = confirmRequest;
    if (!request) return;
    if (blockStaleAction() || (request.kind === "stop" && viewsUnavailableRef.current)) {
      closeConfirmRequest();
      if (request.kind === "stop" && viewsUnavailableRef.current && !staleRef.current) {
        notify.warning(t("tasks.viewsUnavailableAction"));
      }
      void load(undefined, "refresh");
      return;
    }
    const latestCenter = centerRef.current;
    const runs = allLocationRuns(latestCenter);
    const run = runs.find((item) => item.id === request.runId) ?? null;
    const recording = run
      ? viewsUnavailableRef.current
        ? null
        : recordingForRun(run, viewsRef.current)
      : null;
    if (!run || !validateActionRequest(request, run, recording)) {
      closeConfirmRequest();
      notify.warning(t("tasks.confirmStale"));
      void load(undefined, "refresh");
      return;
    }
    const key = actionLockKey(request);
    if (request.kind === "stop") {
      const expectedSessionId = request.recordingSessionId;
      const roomId = run.room?.id;
      if (
        !expectedSessionId ||
        !expectedSessionId.trim() ||
        !roomId ||
        !recording ||
        recording.sessionId !== expectedSessionId ||
        recording.roomId !== roomId
      ) {
        closeConfirmRequest();
        notify.warning(t("tasks.confirmStale"));
        void load(undefined, "refresh");
        return;
      }
      if (!acquireActionLock(key, true)) {
        closeConfirmRequest();
        return;
      }
      closeConfirmRequest();
      try {
        await recordStop(roomId, request.recordingSessionId);
        await load(undefined, "refresh");
      } catch (err) {
        if (!isProxyError(err)) notify.error(err);
        void load(undefined, "refresh");
      } finally {
        releaseActionLock(key, true);
      }
      return;
    }
    const task = run.tasks.find((item) => item.id === request.taskId);
    if (!task || !task.sessionId) {
      closeConfirmRequest();
      notify.warning(t("tasks.confirmStale"));
      void load(undefined, "refresh");
      return;
    }
    if (request.kind === "cancel") {
      if (!acquireActionLock(key, true)) {
        closeConfirmRequest();
        return;
      }
      closeConfirmRequest();
      try {
        const count = await postCancel(task.sessionId, task.kind === "merge" ? undefined : task.id);
        notify.info(t(cancelFeedbackKey(count)));
        await load(undefined, "refresh");
      } catch (err) {
        notify.error(err);
        void load(undefined, "refresh");
      } finally {
        releaseActionLock(key, true);
      }
      return;
    }
    // retry：提交后立刻反馈并切换到「进行中」；完成/取消/失败只通知一次且不再改写导航。
    // 同会话重试锁在模块级，离页返回后即使旧失败任务仍在快照里也不能再次进入重试。
    const retryKind = retryActionKindOf(task);
    if (!retryKind) {
      closeConfirmRequest();
      notify.warning(t("tasks.confirmStale"));
      void load(undefined, "refresh");
      return;
    }
    const retrySessionId = task.sessionId;
    if (!acquireSessionRetry(task.id, retrySessionId)) {
      closeConfirmRequest();
      notify.warning(t("tasks.retryBusy"));
      return;
    }
    closeConfirmRequest();
    const retryCommand = async () => {
      if (retryKind === "finalize") {
        if (!task.sessionId) return;
        await finalizeRetry(task.sessionId);
        return;
      }
      if (retryKind === "burn") {
        if (!task.sessionId) return;
        await sessionBurnRetry(task.sessionId);
        return;
      }
      if (!task.sessionId) return;
      await postRetry(task.sessionId, {
        runId: request.runId,
        taskId: task.id,
        taskKind: task.kind,
        clipIndex: task.clipIndex,
        clipCount: task.clipCount,
      });
    };
    startRetryAction({
      kind: retryKind,
      run: retryCommand,
      notifyStarted: (kind) => notify.info(t(retryStartedNoticeKey(kind))),
      notifySucceeded: (kind) => notify.success(t(retryDoneNoticeKey(kind))),
      notifyCancelled: () => notify.info(t("tasks.retryCancelled")),
      notifyFailed: (_kind, err) =>
        notify.error(
          formatTaskActionError(
            err,
            {
              action: "open_task",
              retryAllowed: false,
              taskKind: task.kind,
              postMode: task.detail,
              surface: "media",
            },
            taskMessageTranslator(t),
            i18n.resolvedLanguage ?? i18n.language,
          ),
          t("tasks.retryFailed"),
        ),
      reveal: (isPending) => {
        void revealAfterRetry(request.runId, run, isPending);
      },
      refresh: () => {
        void load(undefined, "event");
      },
      release: () => releaseSessionRetry(task.id, retrySessionId),
      isMounted: () => mountedRef.current,
      navigationToken: () => userNavSeqRef.current,
    });
  };

  const copyDiagnostics = async (run: RunView) => {
    const recording = viewsUnavailableRef.current ? null : recordingForRun(run, views);
    const reportId = reportIdForRun(run, recording);
    const report = reportId ? reportsById[reportId] : undefined;
    const reportLines = formatRecordingReport(report, taskMessageTranslator(t), {
      detail: true,
      localizeQuality: qualityText,
      localizeLine: lineText,
    }).map((line) => line.text);
    const text = formatRunDiagnostics(run, {
      formatTime,
      formatDuration,
      formatSpec: mediaSpecLabel,
      localizeQuality: qualityText,
      localizeLine: lineText,
      missingLineLabel: t("monitor.lineNameUnavailable"),
      localizeCodec: recordingCodecLabel,
      localizeFormat: sourceFormatLabel,
      recording,
      reportLines,
    });
    try {
      await navigator.clipboard.writeText(text);
      notify.success(t("tasks.copied"));
    } catch (err) {
      notify.error(err);
    }
  };

  const incidentTitle = useCallback(
    (incident: Incident, run: RunView | undefined, room?: RunRoom | null) =>
      incidentTitleText(
        incident,
        run,
        room,
        (key, params) => (params ? t(key, params) : t(key)),
        platformLabel,
      ),
    [platformLabel, t],
  );

  const incidentDetail = useCallback(
    (incident: Incident, context?: IncidentDetailContext) => {
      const language = i18n.resolvedLanguage ?? i18n.language;
      return incidentDetailText(
        incident,
        (key, params) => (params ? t(key, params) : t(key)),
        (detail) => localizedTaskText(t, language, detail),
        context,
        language,
      );
    },
    [i18n.language, i18n.resolvedLanguage, t],
  );

  const ready = loaded && !loadFailed && !unsupported;
  const summary = summaryCounts(center, autoMergeUnavailable ? 0 : allAutoMergeTodos.length);
  const metrics = platformMetricSummary(center);
  const roomMetrics = platformRoomMetricSummary(center);
  const accountMetric = accountMetricDisplay(metrics);
  const accountTone = accountMetric.tone;
  const pendingTone =
    autoMergeUnavailable || summary.pending > 0 ? "warn" : "ok";
  const pendingValue = autoMergeUnavailable
    ? incompletePendingLabel(summary.pending)
    : String(summary.pending);
  // 待确认提示只使用互斥房态口径（不含暂停），避免旧快照 unconfirmedRoomIds 把暂停重复计入。
  const pendingRooms = roomMetrics.unknown;
  const liveHintBase =
    pendingRooms > 0
      ? `${t("tasks.kpiLiveHint")} ${t("tasks.kpiUnconfirmedUnit", {
          n: pendingRooms,
        })}`
      : t("tasks.kpiLiveHint");
  const liveHint =
    roomMetrics.paused > 0
      ? `${liveHintBase} ${t("tasks.kpiPausedUnit", { n: roomMetrics.paused })}`
      : liveHintBase;
  const partialNotices: string[] = [];
  if (ready && stale) {
    partialNotices.push(
      t("tasks.partialSnapshotStale", {
        time: center.generatedAt ? formatTime(center.generatedAt) : "—",
      }),
    );
  }
  if (ready && viewsUnavailable) partialNotices.push(t("tasks.partialViewsUnavailable"));
  if (ready && autoMergeUnavailable) {
    partialNotices.push(t("tasks.partialAutoMergeUnavailable"));
  }
  const kpiItems = [
    {
      key: "accounts",
      icon: <UserCheck size={14} strokeWidth={1.7} aria-hidden="true" />,
      label: t("tasks.kpiAccounts"),
      value: accountMetric.value,
      unit:
        metrics.authUnknown > 0 ? t("tasks.kpiUnknownUnit", { n: metrics.authUnknown }) : null,
      iconTone: accountTone === "ok" ? "ok" : accountTone === "warn" ? "warn" : "neutral",
      valueTone: accountTone === "ok" ? "ok" : accountTone === "warn" ? "warn" : undefined,
      hint:
        metrics.authUnknown > 0
          ? t("tasks.kpiAccountsUnknownHint")
          : t("tasks.kpiAccountsHint"),
    },
    {
      key: "rooms",
      icon: <Monitor size={14} strokeWidth={1.7} aria-hidden="true" />,
      label: t("tasks.summaryRooms"),
      value: String(summary.rooms),
      unit: null,
      iconTone: "neutral",
      valueTone: undefined,
      hint: t("tasks.kpiRoomsHint"),
    },
    {
      key: "live",
      icon: <Radio size={14} strokeWidth={1.7} aria-hidden="true" />,
      label: t("tasks.summaryLive"),
      value: String(summary.live),
      unit: null,
      iconTone: "live",
      valueTone: undefined,
      hint: liveHint,
    },
    {
      key: "recording",
      icon: <Video size={14} strokeWidth={1.7} aria-hidden="true" />,
      label: t("tasks.summaryRecording"),
      value: String(summary.recording),
      unit: null,
      iconTone: "rec",
      valueTone: undefined,
      hint: t("tasks.kpiRecordingHint"),
    },
    {
      key: "pending",
      icon: <ListTodo size={14} strokeWidth={1.7} aria-hidden="true" />,
      label: t("tasks.kpiPending"),
      value: pendingValue,
      unit: autoMergeUnavailable && summary.pending === 0 ? null : t("tasks.unitItems"),
      iconTone: pendingTone,
      valueTone: pendingTone === "warn" ? "warn" : "ok",
      hint: autoMergeUnavailable
        ? t("tasks.kpiPendingUnavailableHint")
        : t("tasks.kpiPendingHint"),
    },
  ];
  const snapshotText =
    ready && center.generatedAt
      ? stale
        ? t("tasks.snapshotStale", { time: formatTime(center.generatedAt) })
        : t("tasks.snapshotUpdated", { time: formatTime(center.generatedAt) })
      : "—";
  const diskText =
    center.system.diskFreeBytes != null ? formatBytes(center.system.diskFreeBytes) : "—";
  const detailBusy = runDetailBusy(selected, busyKeys, stale);

  return (
    <PageShell className="tasks-page">
      <div className="tasks-main">
        <h1 className="sr-only">{t("tasks.title")}</h1>

        {ready ? (
          <>
            {partialNotices.length > 0 ? (
              <div className="tasks-inline-notice" role="status">
                <span className="tasks-inline-notice-text">{partialNotices.join(" ")}</span>
                <Button size="sm" variant="secondary" onClick={() => void refresh()}>
                  {t("common.retry")}
                </Button>
              </div>
            ) : null}
            <div className="tasks-topline">
              <section className="tasks-kpi" aria-label={t("tasks.summaryLabel")}>
                {kpiItems.map((item) => (
                  <div key={item.key} className="tasks-kpi-item" title={item.hint}>
                    <span
                      className="tasks-kpi-icon"
                      data-tone={item.iconTone}
                      aria-hidden="true"
                    >
                      {item.icon}
                    </span>
                    <span className="tasks-kpi-label">{item.label}</span>
                    <span className="tasks-kpi-value" data-tone={item.valueTone}>
                      {item.value}
                      {item.unit ? <small>{item.unit}</small> : null}
                    </span>
                    <span className="sr-only">{item.hint}</span>
                  </div>
                ))}
              </section>
              <div className="tasks-top-actions">
                <Button
                  size="sm"
                  variant="secondary"
                  onClick={() => {
                    cancelTaskFocusReturn();
                    setSearchOpen(true);
                  }}
                >
                  {t("tasks.eventSearch")}
                </Button>
                <Button
                  size="sm"
                  variant="secondary"
                  onClick={() => void refresh()}
                >
                  {t("tasks.refresh")}
                </Button>
              </div>
            </div>

            <div className="tasks-platform">
              <PlatformOverview
                center={center}
                views={views}
                viewsUnavailable={viewsUnavailable}
                stale={stale}
                platformFilter={filters.platform}
                onFilter={selectPlatformFilter}
                onShowRecordings={showPlatformRecordings}
                onOpenRun={openRunFromPlatform}
                onOpenAccount={(platform) => openSettingsFromTasks("account", platform)}
                onOpenRoom={(roomId) => onOpenRoom?.(roomId)}
                onDetailOpen={cancelTaskFocusReturn}
              />
            </div>

            <TaskList
              center={center}
              views={currentViews}
              autoMergeTodos={autoMergeUnavailable ? [] : allAutoMergeTodos}
              autoMergeUnavailable={autoMergeUnavailable}
              tab={tab}
              onTabChange={changeTab}
              filters={filters}
              onFiltersChange={changeFilters}
              onClearFilters={clearFilters}
              onExitRecordingsOnly={exitRecordingsOnly}
              onRetryLoad={() => void refresh()}
              sorts={sorts}
              onSortChange={handleSortChange}
              selectedId={selectedId}
              onOpenRun={openRun}
              onStopRecording={requestStop}
              onCancelTask={requestCancel}
              onRetryTask={requestRetry}
              onOpenSettings={openSettingsFromTasks}
              onOpenRoom={(roomId) => onOpenRoom?.(roomId)}
              onOpenRoomFiles={
                onOpenRoomFiles ? (roomId) => onOpenRoomFiles(roomId) : undefined
              }
              onOpenMonitor={onOpenMonitor}
              onShowRecentFailures={showRecentFailures}
              refreshAutoMerge={refreshAutoMerge}
              isBusy={isBusy}
              incidentTitle={incidentTitle}
              incidentDetail={incidentDetail}
              historyLimit={historyLimit}
              historyMax={HISTORY_MAX}
              historyRowHeight={HISTORY_ROW}
              historyViewport={HISTORY_VIEWPORT}
              historyOverscan={HISTORY_OVERSCAN}
              loadingMore={loadingMore}
              onLoadMore={() => void loadMore()}
            />
          </>
        ) : unsupported ? (
          <PageEmpty
            className="tasks-load-error"
            title={t("tasks.desktopOnlyTitle")}
            description={t("tasks.desktopOnlyBody")}
            icon={<EmptyArt kind="tasks" />}
          />
        ) : loadFailed ? (
          <PageEmpty
            className="tasks-load-error"
            title={t("tasks.loadFailedTitle")}
            description={t("tasks.loadFailedBody")}
            icon={<EmptyArt kind="tasks" />}
            action={
              <Button size="sm" variant="secondary" onClick={() => void load(undefined, "refresh")}>
                {t("common.retry")}
              </Button>
            }
          />
        ) : (
          <div className="tasks-loading" role="status" aria-live="polite">
            {t("tasks.loading")}
          </div>
        )}
      </div>

      <footer className="tasks-statusbar" aria-label={t("tasks.systemStatusLabel")}>
        {ready ? (
          <div className="tasks-statusbar-left">
            <span
              className={cx("tasks-status-item", center.system.ffmpegOk ? "is-ok" : "is-bad")}
              title={
                center.system.ffmpegOk
                  ? t("tasks.systemFfmpegOk")
                  : t("tasks.incidentFfmpegMissing")
              }
            >
              {center.system.ffmpegOk
                ? t("tasks.systemFfmpegOk")
                : t("tasks.systemFfmpegMissing")}
            </span>
            <span className="tasks-status-divider" aria-hidden="true" />
            <span
              className={cx("tasks-status-item", center.system.diskLow && "is-warn")}
              title={
                center.system.diskLow
                  ? t("tasks.incidentDiskLowDetail")
                  : t("tasks.systemDisk")
              }
            >
              {t("tasks.systemDisk")} {diskText}
              {center.system.diskLow ? ` ${t("tasks.incidentDiskLow")}` : ""}
            </span>
            <span className="tasks-status-divider" aria-hidden="true" />
            <span
              className="tasks-status-item tasks-status-path"
              title={center.system.mediaRoot || undefined}
            >
              {t("tasks.mediaDir")} {center.system.mediaRoot || "—"}
            </span>
          </div>
        ) : (
          <span className="tasks-status-item">
            {unsupported
              ? t("tasks.desktopOnlyTitle")
              : loadFailed
                ? t("tasks.loadFailedTitle")
                : snapshotText}
          </span>
        )}
        <span className="tasks-status-snapshot">{snapshotText}</span>
      </footer>

      <TaskEventSearchDialog
        open={searchOpen}
        onOpenChange={setSearchOpen}
        initialPlatform={filters.platform}
        platformIds={platformIds}
        onLocate={locateHit}
        onOpenFiles={onOpenRoomFiles ? (roomId) => onOpenRoomFiles(roomId) : undefined}
      />

      <TaskActionConfirmDialog
        request={confirmRequest}
        restoreFocus={!confirmFocusOwnedRef.current}
        onConfirm={() => void runConfirmAction()}
        onCancel={() => closeConfirmRequest()}
      />

      {selected
        ? (() => {
            const selectedRecording = recordingForRun(selected, currentViews);
            const selectedReportId = reportIdForRun(selected, selectedRecording);
            return (
              <TaskDetailDrawer
                key={selected.id}
                run={selected}
                recording={selectedRecording}
                report={selectedReportId ? reportsById[selectedReportId] : undefined}
                events={detailEvents}
                eventsHasMore={detailEventsHasMore}
                eventsLoading={detailEventsLoading}
                eventsLoadingMore={detailEventsLoadingMore}
                eventsError={detailEventsError}
                onLoadEarlier={loadEarlierDetailEvents}
                eventsOlderPinned={detailHistoryPinned}
                eventsLoadingLatest={detailLatestLoading}
                eventsLatestError={detailLatestError}
                eventsLatestRevision={detailLatestRevision}
                onLoadLatest={loadLatestDetailEvents}
                busy={detailBusy}
                busyKeys={busyKeys}
                stale={stale}
                canOpenFiles={!!selected.room && !!onOpenRoomFiles}
                onClose={closeRunDrawer}
                onCancel={(task, trigger) =>
                  requestCancel(selected, task, { trigger, drawer: true })
                }
                onRetry={(task, trigger) =>
                  requestRetry(task, selected, { trigger, drawer: true })
                }
                onStopRecording={(trigger) => requestStop(selected, { trigger, drawer: true })}
                onOpenFiles={() => {
                  if (selected.room && onOpenRoomFiles) onOpenRoomFiles(selected.room.id);
                }}
                onCopy={() => void copyDiagnostics(selected)}
                initialTab={detailTab}
                initialEventId={locatedEventId}
              />
            );
          })()
        : null}
    </PageShell>
  );
}
