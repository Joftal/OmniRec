import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type ReactNode,
  type UIEvent as ReactUIEvent,
} from "react";
import { ArrowDown, ArrowUp, ChevronsUpDown, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import type { AutoMergeItem } from "../../lib/ipc";
import type { Incident } from "../../lib/bindings/Incident";
import type { RoomView } from "../../lib/bindings/RoomView";
import type { RunRoom } from "../../lib/bindings/RunRoom";
import type { RunView } from "../../lib/bindings/RunView";
import type { TaskCenter } from "../../lib/bindings/TaskCenter";
import type { TaskView } from "../../lib/bindings/TaskView";
import { Button, cx } from "../../components/ui/Controls";
import { SearchField } from "../../components/arc/search-field/search-field";
import { SelectMenu } from "../../components/ui/SelectMenu";
import InlineEmpty from "../../components/ui/InlineEmpty";
import AutoMergeTodos from "./AutoMergeTodos";
import { KIND_KEYS, platformName } from "./TaskPresentation";
import { recordingForRun } from "./runStatus";
import {
  TASK_KINDS,
  TASK_TABS,
  allLocationRuns,
  filterIncidents,
  type IncidentDisplayInfo,
  filterAutoMergeTodos,
  filterRuns,
  createHistoryRevealGate,
  historyRecordCount,
  historyRevealScrollTop,
  historyWithAttention,
  incompletePendingLabel,
  isActiveRun,
  knownPlatformIds,
  matchesHistoryResult,
  prepareIncidentDisplays,
  recentFailureCount,
  resetTaskListScroll,
  roomFilterLabel,
  runResult,
  sortAutoMergeTodos,
  sortIncidents,
  sortRuns,
  tabCounts,
  type HistoryResult,
  type IncidentDetailContext,
  type ListFilters,
  type SortMap,
  type TaskTab,
} from "./taskListLogic";
import {
  ActiveRunRow,
  HistoryRunRow,
  PendingIncidentRow,
  QueuedRunRow,
} from "./TaskListRows";
import type { TaskListFocusSource } from "./taskFocus.ts";

const EMPTY_INCIDENT_DISPLAYS: ReadonlyMap<string, IncidentDisplayInfo> = new Map();

const TAB_LABEL_KEYS: Record<TaskTab, string> = {
  running: "tasks.tabRunning",
  queued: "tasks.tabQueued",
  pending: "tasks.tabPending",
  history: "tasks.tabHistory",
};

type Column = { label: string; sortKey?: string; align?: "right" };

const COLUMNS: Record<TaskTab, Column[]> = {
  running: [
    { label: "host", sortKey: "host" },
    { label: "platformRoom" },
    { label: "stage", sortKey: "status" },
    { label: "spec" },
    { label: "startedDuration", sortKey: "startedAt" },
    { label: "size", sortKey: "bytes", align: "right" },
    { label: "actions", align: "right" },
  ],
  queued: [
    { label: "host", sortKey: "host" },
    { label: "platformRoom" },
    { label: "reason" },
    { label: "spec" },
    { label: "durationSize" },
    { label: "wait", sortKey: "wait" },
    { label: "actions", align: "right" },
  ],
  pending: [
    { label: "item", sortKey: "title" },
    { label: "platformRoom" },
    { label: "type" },
    { label: "detail" },
    { label: "at", sortKey: "at" },
    { label: "actions", align: "right" },
  ],
  history: [
    { label: "host", sortKey: "host" },
    { label: "platformRoom" },
    { label: "result", sortKey: "outcome" },
    { label: "actualSpec" },
    { label: "rangeDuration", sortKey: "endedAt" },
    { label: "sizeArtifact", sortKey: "bytes", align: "right" },
    { label: "actions", align: "right" },
  ],
};

const COLUMN_LABEL_KEYS: Record<string, string> = {
  host: "tasks.colHost",
  platformRoom: "tasks.colPlatformRoom",
  stage: "tasks.colStage",
  spec: "tasks.colSpec",
  startedDuration: "tasks.colStartedDuration",
  size: "tasks.colSize",
  actions: "tasks.colActions",
  reason: "tasks.colReason",
  durationSize: "tasks.colDurationSize",
  wait: "tasks.colWait",
  item: "tasks.colItem",
  type: "tasks.colType",
  detail: "tasks.colDetail",
  at: "tasks.colAt",
  result: "tasks.colResult",
  actualSpec: "tasks.colActualSpec",
  rangeDuration: "tasks.colRangeDuration",
  sizeArtifact: "tasks.colSizeArtifact",
};

// 当前已加载历史的结果分段只覆盖已加载记录；近 24h 失败含分页外场次，单独作为快捷过滤入口。
const RESULT_ORDER: HistoryResult[] = [
  "all",
  "done",
  "partial",
  "failed",
  "cancelled",
  "interrupted",
];

const RESULT_LABEL_KEYS: Record<HistoryResult, string> = {
  all: "tasks.filterAll",
  done: "tasks.resultSuccess",
  partial: "tasks.resultPartial",
  failed: "tasks.resultFailed",
  cancelled: "tasks.resultCancelled",
  interrupted: "tasks.resultInterrupted",
  recentFailed: "tasks.resultRecentFailed",
};

export type TaskListProps = {
  center: TaskCenter;
  views: Record<string, RoomView>;
  autoMergeTodos: AutoMergeItem[];
  autoMergeUnavailable: boolean;
  tab: TaskTab;
  onTabChange: (tab: TaskTab) => void;
  filters: ListFilters;
  onFiltersChange: (patch: Partial<ListFilters>) => void;
  onClearFilters: () => void;
  onExitRecordingsOnly: () => void;
  onRetryLoad: () => void;
  sorts: SortMap;
  onSortChange: (tab: TaskTab, key: string) => void;
  selectedId: string | null;
  onOpenRun: (runId: string, source?: TaskListFocusSource) => void;
  onStopRecording: (run: RunView, source?: TaskListFocusSource) => void;
  onCancelTask: (run: RunView, task: TaskView, source?: TaskListFocusSource) => void;
  onRetryTask: (task: TaskView, run?: RunView, source?: TaskListFocusSource) => void;
  onOpenSettings: (page: "account" | "storage" | "system", platform?: string) => void;
  onOpenRoom: (roomId: string) => void;
  onOpenRoomFiles?: (roomId: string) => void;
  onOpenMonitor?: () => void;
  onShowRecentFailures: () => void;
  refreshAutoMerge: () => void;
  isBusy: (key: string) => boolean;
  incidentTitle: (incident: Incident, run: RunView | undefined, room?: RunRoom | null) => string;
  incidentDetail: (incident: Incident, context?: IncidentDetailContext) => string | null;
  historyLimit: number;
  historyMax: number;
  historyRowHeight: number;
  historyViewport: number;
  historyOverscan: number;
  loadingMore: boolean;
  onLoadMore: () => void;
};

export default function TaskList({
  center,
  views,
  autoMergeTodos: allAutoMergeTodos,
  autoMergeUnavailable,
  tab,
  onTabChange,
  filters,
  onFiltersChange,
  onClearFilters,
  onExitRecordingsOnly,
  onRetryLoad,
  sorts,
  onSortChange,
  selectedId,
  onOpenRun,
  onStopRecording,
  onCancelTask,
  onRetryTask,
  onOpenSettings,
  onOpenRoom,
  onOpenRoomFiles,
  onOpenMonitor,
  onShowRecentFailures,
  refreshAutoMerge,
  isBusy,
  incidentTitle,
  incidentDetail,
  historyLimit,
  historyMax,
  historyRowHeight,
  historyViewport,
  historyOverscan,
  loadingMore,
  onLoadMore,
}: TaskListProps) {
  const { t } = useTranslation();
  const translate = useCallback(
    (key: string, params?: Record<string, string>) => (params ? t(key, params) : t(key)),
    [t],
  );
  const platformLabel = useCallback(
    (platform: string) => {
      const label = platformName(t, platform);
      return label && label !== `platformName.${platform}` ? label : platform;
    },
    [t],
  );

  const listing = useMemo(
    () => ({
      active: center.running.filter(isActiveRun),
      queued: center.running.filter((run) => run.state === "queued"),
      history: center.history,
    }),
    [center.running, center.history],
  );
  const allRuns = useMemo(() => allLocationRuns(center), [center]);
  const accountPlatforms = useMemo(
    () => new Set(knownPlatformIds(center)),
    [center],
  );
  const incidentDisplays = useMemo(
    () =>
      tab === "pending"
        ? prepareIncidentDisplays(center.incidents, {
            views,
            runs: allRuns,
            incidentTitle,
            incidentDetail,
            translate,
            platformLabel,
            accountPlatforms,
          })
        : EMPTY_INCIDENT_DISPLAYS,
    [
      tab,
      center.incidents,
      views,
      allRuns,
      incidentTitle,
      incidentDetail,
      translate,
      platformLabel,
      accountPlatforms,
    ],
  );
  const counts = useMemo(
    () => tabCounts(center, allAutoMergeTodos.length),
    [center, allAutoMergeTodos.length],
  );
  const sort = sorts[tab];
  const now = useMemo(
    () => center.generatedAt || Math.floor(Date.now() / 1000),
    [center.generatedAt],
  );

  const filteredRunning = useMemo(
    () =>
      tab === "running"
        ? sortRuns(
            filterRuns(listing.active, "running", filters, platformLabel),
            "running",
            sort,
            platformLabel,
            now,
          )
        : [],
    [tab, listing.active, filters, platformLabel, sort, now],
  );
  const filteredQueued = useMemo(
    () =>
      tab === "queued"
        ? sortRuns(
            filterRuns(listing.queued, "queued", filters, platformLabel),
            "queued",
            sort,
            platformLabel,
            now,
          )
        : [],
    [tab, listing.queued, filters, platformLabel, sort, now],
  );
  const historyBase = useMemo(
    () =>
      tab === "history"
        ? filterRuns(listing.history, "history", { ...filters, result: "all" }, platformLabel)
        : [],
    [tab, listing.history, filters, platformLabel],
  );
  const historyAttentionBase = useMemo(
    () =>
      tab === "history"
        ? filterRuns(
            historyWithAttention(center),
            "history",
            { ...filters, result: "all" },
            platformLabel,
          )
        : [],
    [tab, center, filters, platformLabel],
  );
  const filteredHistory = useMemo(() => {
    if (tab !== "history") return [];
    const source = filters.result === "recentFailed" ? historyAttentionBase : historyBase;
    return sortRuns(
      source.filter((run) => matchesHistoryResult(run, filters.result)),
      "history",
      sort,
      platformLabel,
      now,
    );
  }, [tab, historyBase, historyAttentionBase, filters.result, sort, platformLabel, now]);
  const filteredIncidents = useMemo(() => {
    if (tab !== "pending") return [];
    const filtered = filterIncidents(
      center.incidents,
      filters,
      platformLabel,
      undefined,
      incidentDisplays,
    );
    return sortIncidents(filtered, sort, { displays: incidentDisplays });
  }, [tab, center.incidents, filters, platformLabel, incidentDisplays, sort]);
  const autoMergeTodos = useMemo(
    () =>
      tab === "pending"
        ? sortAutoMergeTodos(
            filterAutoMergeTodos(allAutoMergeTodos, filters, platformLabel),
            sort,
          )
        : [],
    [tab, allAutoMergeTodos, filters, platformLabel, sort],
  );
  const showAutoMerge =
    tab === "pending" && filters.kind !== "failure" && filters.kind !== "incident";
  const mergeBoxEmpty =
    !autoMergeUnavailable &&
    !(showAutoMerge && !autoMergeUnavailable && autoMergeTodos.length > 0);
  const pendingRecentFailures = useMemo(
    () =>
      recentFailureCount(historyWithAttention(center), {
        platform: filters.platform,
        roomId: filters.roomId,
      }),
    [center, filters.platform, filters.roomId],
  );
  const recentFailedGlobalTotal = useMemo(
    () =>
      Math.max(
        Number(center.summary.failed) || 0,
        recentFailureCount(historyWithAttention(center), { platform: null, roomId: null }),
      ),
    [center],
  );

  const historyResultCounts = useMemo(() => {
    if (tab !== "history") return null;
    const countsByResult: Record<HistoryResult, number> = {
      all: historyBase.length,
      done: 0,
      partial: 0,
      failed: 0,
      cancelled: 0,
      interrupted: 0,
      recentFailed: 0,
    };
    for (const run of historyBase) {
      const key = runResult(run);
      if (key !== "other") countsByResult[key] += 1;
    }
    for (const run of historyAttentionBase) {
      if (matchesHistoryResult(run, "recentFailed")) countsByResult.recentFailed += 1;
    }
    return countsByResult;
  }, [tab, historyBase, historyAttentionBase]);

  const platformOptions = useMemo(
    () => [
      { value: "all", label: t("tasks.allPlatforms") },
      ...knownPlatformIds(center).map((platform) => ({
        value: platform,
        label: platformLabel(platform),
      })),
    ],
    [center, platformLabel, t],
  );

  const typeOptions = useMemo(() => {
    if (tab === "pending") {
      return [
        { value: "all", label: t("tasks.allPendingTypes") },
        { value: "failure", label: t("tasks.pendingTypeFailure") },
        { value: "incident", label: t("tasks.pendingTypeIncident") },
        { value: "suggestion", label: t("tasks.pendingTypeSuggestion") },
      ];
    }
    return [
      { value: "all", label: t("tasks.allTypes") },
      ...TASK_KINDS.map((kind) => ({
        value: kind,
        label: t(KIND_KEYS[kind] ?? "tasks.kindPost"),
      })),
    ];
  }, [tab, t]);

  const filtersActive = Boolean(
    filters.query.trim() ||
      filters.platform ||
      filters.roomId ||
      filters.kind !== "all" ||
      filters.recordingsOnly ||
      (tab === "history" && filters.result !== "all"),
  );
  const shownCount =
    tab === "pending"
      ? filteredIncidents.length + autoMergeTodos.length
      : tab === "history"
        ? filteredHistory.length
        : tab === "running"
          ? filteredRunning.length
          : filteredQueued.length;
  const totalCount =
    tab === "history" && filters.result === "recentFailed"
      ? recentFailedGlobalTotal
      : counts[tab];
  const baseRecordCount =
    tab === "history" ? historyRecordCount(center, filters.result) : counts[tab];
  const pendingCountLabel = autoMergeUnavailable
    ? incompletePendingLabel(counts.pending)
    : String(counts.pending);
  const pendingUnavailableTotal =
    tab === "pending" && autoMergeUnavailable ? pendingCountLabel : null;
  const totalDisplay = pendingUnavailableTotal ?? String(totalCount);
  const countLabel = filtersActive
    ? t("tasks.countFiltered", { shown: shownCount, total: totalDisplay })
    : t("tasks.countTotal", { total: totalDisplay });

  const roomLabel = useMemo(
    () => roomFilterLabel(filters.roomId, views, allRuns),
    [filters.roomId, views, allRuns],
  );

  const bodyRef = useRef<HTMLDivElement | null>(null);
  const panelBodyRef = useRef<HTMLDivElement | null>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewport, setViewport] = useState(historyViewport);
  const [revealedId, setRevealedId] = useState<string | null>(null);
  const revealGate = useRef(createHistoryRevealGate());

  useEffect(() => {
    if (!selectedId) return;
    setRevealedId(selectedId);
  }, [selectedId]);

  useEffect(() => {
    const body = bodyRef.current;
    if (!body) return;
    const update = () => setViewport(body.clientHeight || historyViewport);
    update();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(update);
    observer.observe(body);
    return () => observer.disconnect();
  }, [historyViewport]);

  // 切页/筛选/排序回到顶部；pending 滚外层 panel-body，其它页签（含虚拟历史）滚内层表体。
  // 与定位滚动同属布局阶段，保证筛选后先复位再滚动到目标行；依赖不含轮询快照，轮询不重置滚动。
  useLayoutEffect(() => {
    resetTaskListScroll(bodyRef.current, panelBodyRef.current);
    setScrollTop(0);
  }, [
    tab,
    filters.platform,
    filters.roomId,
    filters.kind,
    filters.result,
    filters.query,
    sort.key,
    sort.dir,
  ]);

  const historyTotal = filteredHistory.length;

  // 定位/打开历史行时，目标行不在当前虚拟视口内才滚动过去；每次选中只处理一次，
  // 后续轮询或用户滚动不会反复把列表拉回目标行。
  useLayoutEffect(() => {
    if (!selectedId) {
      revealGate.current.consume(null);
      return;
    }
    if (tab !== "history") return;
    const body = bodyRef.current;
    if (!body) return;
    const index = filteredHistory.findIndex((run) => run.id === selectedId);
    if (index < 0) return;
    if (!revealGate.current.consume(selectedId)) return;
    const nextTop = historyRevealScrollTop({
      index,
      rowHeight: historyRowHeight,
      scrollTop: body.scrollTop,
      viewportHeight: body.clientHeight || viewport || historyViewport,
      totalRows: filteredHistory.length,
    });
    if (nextTop == null) return;
    body.scrollTo({ top: nextTop });
    setScrollTop(nextTop);
  }, [tab, selectedId, filteredHistory, historyRowHeight, historyViewport, viewport]);
  const historyStart = Math.min(
    historyTotal,
    Math.max(0, Math.floor(scrollTop / historyRowHeight) - historyOverscan),
  );
  const historyEnd = Math.max(
    historyStart,
    Math.min(
      historyTotal,
      Math.ceil((scrollTop + viewport) / historyRowHeight) + historyOverscan,
    ),
  );
  const visibleHistory = filteredHistory.slice(historyStart, historyEnd);

  const onBodyScroll = (event: ReactUIEvent<HTMLDivElement>) => {
    if (tab === "history") setScrollTop(event.currentTarget.scrollTop);
  };

  const onTabKeyDown = (event: ReactKeyboardEvent<HTMLButtonElement>) => {
    const index = TASK_TABS.indexOf(tab);
    let nextIndex = -1;
    if (event.key === "ArrowRight") nextIndex = (index + 1) % TASK_TABS.length;
    else if (event.key === "ArrowLeft") nextIndex = (index - 1 + TASK_TABS.length) % TASK_TABS.length;
    else if (event.key === "Home") nextIndex = 0;
    else if (event.key === "End") nextIndex = TASK_TABS.length - 1;
    if (nextIndex < 0) return;
    event.preventDefault();
    const next = TASK_TABS[nextIndex];
    onTabChange(next);
    requestAnimationFrame(() => {
      document.getElementById(`tasks-tab-${next}`)?.focus();
    });
  };

  const noRecords = baseRecordCount === 0;
  const emptyCopy = noRecords
    ? tab === "running"
      ? { title: t("tasks.emptyRunning"), desc: t("tasks.emptyRunningHint"), icon: "tasks" as const }
      : tab === "queued"
        ? { title: t("tasks.emptyQueued"), desc: t("tasks.emptyQueuedHint"), icon: "tasks" as const }
        : tab === "pending"
          ? { title: t("tasks.emptyPending"), desc: t("tasks.emptyPendingHint"), icon: "tasks" as const }
          : { title: t("tasks.emptyHistory"), desc: t("tasks.emptyHistoryHint"), icon: "tasks" as const }
    : {
        title: t("tasks.emptyFilteredTitle"),
        desc: t("tasks.emptyFilteredHint"),
        icon: "search" as const,
      };

  let emptyActions: ReactNode = null;
  if (filtersActive || onOpenMonitor) {
    emptyActions = (
      <div className="tasks-empty-actions">
        {filtersActive ? (
          <Button size="sm" variant="secondary" onClick={onClearFilters}>
            {t("tasks.clearSearchAndFilters")}
          </Button>
        ) : null}
        {onOpenMonitor ? (
          <Button size="sm" variant="secondary" onClick={onOpenMonitor}>
            {t("tasks.emptyAction")}
          </Button>
        ) : null}
      </div>
    );
  }

  const columns = COLUMNS[tab];
  const panelLabel = t("tasks.listLabel");
  const tabLabel = t(TAB_LABEL_KEYS[tab]);
  const scopeText = filters.recordingsOnly
    ? t("tasks.scopeRecordings")
    : tab === "history" && filters.result === "recentFailed"
      ? t("tasks.scopeRecentFailed")
      : tab === "history"
        ? t("tasks.scopeHistory", { n: center.history.length })
        : t("tasks.scopeList");

  return (
    <section className="tasks-panel" data-tab={tab} aria-label={panelLabel}>
      <div
        className="tasks-tabs"
        role="tablist"
        aria-label={t("tasks.tabsLabel")}
      >
        {TASK_TABS.map((item) => (
          <button
            key={item}
            type="button"
            role="tab"
            id={`tasks-tab-${item}`}
            aria-selected={tab === item}
            aria-controls="tasks-table-body"
            tabIndex={tab === item ? 0 : -1}
            className="tasks-tab focus-ring"
            title={t(TAB_LABEL_KEYS[item])}
            onClick={() => onTabChange(item)}
            onKeyDown={onTabKeyDown}
          >
            {t(TAB_LABEL_KEYS[item])}
            <span className="tasks-tab-count tnum">
              {item === "pending" ? pendingCountLabel : counts[item]}
            </span>
          </button>
        ))}
      </div>

      <div className="tasks-toolbar">
        <SearchField
          label={t("tasks.searchAriaLabel")}
          aria-label={t("tasks.searchAriaLabel")}
          hideLabel
          size="md"
          value={filters.query}
          onValueChange={(value) => onFiltersChange({ query: value })}
          placeholder={t("tasks.searchPlaceholder")}
          clearLabel={t("common.clear")}
          spellCheck={false}
          rootClassName="tasks-search"
        />
        <SelectMenu
          variant="chip"
          align="start"
          active={filters.platform != null}
          value={filters.platform ?? "all"}
          onChange={(value) => onFiltersChange({ platform: value === "all" ? null : value })}
          options={platformOptions}
          placeholder={t("tasks.allPlatforms")}
          ariaLabel={t("tasks.platformFilterLabel")}
        />
        <SelectMenu
          variant="chip"
          align="start"
          active={filters.kind !== "all"}
          value={filters.kind}
          onChange={(value) => onFiltersChange({ kind: value })}
          options={typeOptions}
          placeholder={tab === "pending" ? t("tasks.allPendingTypes") : t("tasks.allTypes")}
          ariaLabel={t("tasks.typeFilterLabel")}
        />
        {filters.roomId ? (
          <button
            type="button"
            className="tasks-filter-chip focus-ring"
            title={t("tasks.clearRoomFilter")}
            onClick={() => onFiltersChange({ roomId: null })}
          >
            <span
              className="min-w-0 truncate"
              title={t("tasks.roomFilterChip", { room: roomLabel ?? t("watch.unknownRoom") })}
            >
              {t("tasks.roomFilterChip", { room: roomLabel ?? t("watch.unknownRoom") })}
            </span>
            <X size={12} strokeWidth={1.8} aria-hidden="true" />
          </button>
        ) : null}
        {filters.recordingsOnly ? (
          <button
            type="button"
            className="tasks-filter-chip focus-ring"
            title={t("tasks.clearRecordingsFilter")}
            onClick={onExitRecordingsOnly}
          >
            <span className="min-w-0 truncate" title={t("tasks.recordingsOnlyChip")}>
              {t("tasks.recordingsOnlyChip")}
            </span>
            <X size={12} strokeWidth={1.8} aria-hidden="true" />
          </button>
        ) : null}
        {tab === "history" && historyResultCounts ? (
          <>
            <div
              className="tasks-result-chips"
              role="group"
              aria-label={t("tasks.resultFilterLabel")}
            >
              {RESULT_ORDER.map((result) => {
                const active = filters.result === result;
                const count = historyResultCounts[result];
                return (
                  <button
                    key={result}
                    type="button"
                    className={cx("tasks-result-chip focus-ring", active && "is-active")}
                    aria-pressed={active}
                    onClick={() => onFiltersChange({ result })}
                  >
                    {t(RESULT_LABEL_KEYS[result])}
                    <span className="tnum">{count}</span>
                  </button>
                );
              })}
            </div>
            {historyResultCounts.recentFailed > 0 || filters.result === "recentFailed" ? (
              <div
                className="tasks-result-scope"
                role="group"
                aria-label={t("tasks.resultRecentFailed")}
              >
                <button
                  type="button"
                  className={cx(
                    "tasks-result-scope-btn focus-ring",
                    filters.result === "recentFailed" && "is-active",
                  )}
                  aria-pressed={filters.result === "recentFailed"}
                  title={t("tasks.scopeRecentFailed")}
                  onClick={() => onFiltersChange({ result: "recentFailed" })}
                >
                  {t(RESULT_LABEL_KEYS.recentFailed)}
                  <span className="tnum">{historyResultCounts.recentFailed}</span>
                </button>
              </div>
            ) : null}
          </>
        ) : null}
        <div className="tasks-toolbar-right">
          {tab === "pending" ? (
            <button
              type="button"
              className="tasks-link-btn focus-ring"
              title={t("tasks.pendingRecentFailuresHint")}
              onClick={onShowRecentFailures}
            >
              {t("tasks.pendingRecentFailures", { n: pendingRecentFailures })}
            </button>
          ) : null}
          <span className="tasks-result-count tnum">{countLabel}</span>
          {filtersActive ? (
            <button
              type="button"
              className="tasks-link-btn focus-ring"
              onClick={onClearFilters}
            >
              {t("tasks.clearFilters")}
            </button>
          ) : null}
        </div>
      </div>

      <div ref={panelBodyRef} className="tasks-panel-body">
        <div className="tasks-table-shell">
          <div className="tasks-table" role="table" aria-label={panelLabel} data-tab={tab}>
          <div className="tasks-grid-row tasks-table-head" role="row">
              {columns.map((column) => {
                const label = t(COLUMN_LABEL_KEYS[column.label]);
                if (column.sortKey) {
                  const active = sort.key === column.sortKey;
                  const sortHint = column.sortKey === "endedAt"
                    ? t("tasks.sortByLastActivity", { label })
                    : t("tasks.sortBy", { label });
                  return (
                    <div
                      key={column.label}
                      role="columnheader"
                      aria-sort={active ? (sort.dir === "asc" ? "ascending" : "descending") : "none"}
                      className={cx("tasks-th", column.align === "right" && "is-right")}
                    >
                      <button
                        type="button"
                        className={cx("tasks-sort-btn focus-ring", active && "is-active")}
                        title={sortHint}
                        onClick={() => onSortChange(tab, column.sortKey!)}
                      >
                        <span className="tasks-th-label" title={sortHint}>{label}</span>
                        <span className="tasks-sort-icon" aria-hidden="true">
                          {active ? (
                            sort.dir === "asc" ? (
                              <ArrowUp size={11} strokeWidth={2} />
                            ) : (
                              <ArrowDown size={11} strokeWidth={2} />
                            )
                          ) : (
                            <ChevronsUpDown size={11} strokeWidth={1.8} />
                          )}
                        </span>
                      </button>
                    </div>
                  );
                }
                return (
                  <span
                    key={column.label}
                    role="columnheader"
                    className={cx("tasks-th", column.align === "right" && "is-right")}
                  >
                    <span className="tasks-th-label" title={label}>{label}</span>
                  </span>
                );
              })}
          </div>

          <div
            id="tasks-table-body"
            ref={bodyRef}
            className="tasks-table-body"
            role="rowgroup"
            onScroll={onBodyScroll}
          >
            {tab === "running"
              ? filteredRunning.map((run) => (
                  <ActiveRunRow
                    key={run.id}
                    run={run}
                    view={run.room ? views[run.room.id] : undefined}
                    recording={recordingForRun(run, views)}
                    selected={selectedId === run.id}
                    busy={isBusy}
                    onOpen={(trigger) => onOpenRun(run.id, { trigger })}
                    onStopRecording={(trigger) => onStopRecording(run, { trigger })}
                    onCancelTask={(task, trigger) => onCancelTask(run, task, { trigger })}
                  />
                ))
              : null}

            {tab === "queued"
              ? filteredQueued.map((run) => (
                  <QueuedRunRow
                    key={run.id}
                    run={run}
                    now={now}
                    selected={selectedId === run.id}
                    busy={isBusy}
                    onOpen={(trigger) => onOpenRun(run.id, { trigger })}
                    onCancelTask={(task, trigger) => onCancelTask(run, task, { trigger })}
                  />
                ))
              : null}

            {tab === "pending"
              ? filteredIncidents.map((incident) => {
                  const display = incidentDisplays.get(incident.id);
                  const run = display?.run;
                  const room = display?.room ?? null;
                  const incidentPlatform =
                    display?.platform ??
                    incident.platform ??
                    room?.platform ??
                    run?.room?.platform ??
                    null;
                  return (
                    <PendingIncidentRow
                      key={incident.id}
                      incident={incident}
                      run={run}
                      room={room}
                      busy={isBusy}
                      accountAllowed={
                        !!incidentPlatform && accountPlatforms.has(incidentPlatform)
                      }
                      incidentTitle={incidentTitle}
                      incidentDetail={incidentDetail}
                      onRetryTask={onRetryTask}
                      onOpenSettings={onOpenSettings}
                      onOpenRun={onOpenRun}
                      onOpenRoom={onOpenRoom}
                    />
                  );
                })
              : null}

            {tab === "history" && historyTotal > 0 ? (
              <>
                {historyStart > 0 ? (
                  <div
                    role="presentation"
                    aria-hidden="true"
                    style={{ height: historyStart * historyRowHeight }}
                  />
                ) : null}
                {visibleHistory.map((run) => (
                  <HistoryRunRow
                    key={run.id}
                    run={run}
                    selected={selectedId === run.id}
                    revealed={revealedId === run.id}
                    busy={isBusy}
                    onOpen={(trigger) => onOpenRun(run.id, { trigger })}
                    onRetryTask={(task, trigger) => onRetryTask(task, run, { trigger })}
                    onOpenRoomFiles={
                      onOpenRoomFiles && run.room?.id
                        ? () => onOpenRoomFiles(run.room!.id)
                        : undefined
                    }
                  />
                ))}
                {historyEnd < historyTotal ? (
                  <div
                    role="presentation"
                    aria-hidden="true"
                    style={{ height: (historyTotal - historyEnd) * historyRowHeight }}
                  />
                ) : null}
              </>
            ) : null}

            {shownCount === 0 && !(tab === "pending" && autoMergeUnavailable) ? (
              <div role="row">
                <div
                  role="cell"
                  aria-colspan={columns.length}
                  className="tasks-body-empty"
                >
                  <InlineEmpty
                    icon={emptyCopy.icon}
                    title={emptyCopy.title}
                    description={emptyCopy.desc}
                    action={emptyActions}
                  />
                </div>
              </div>
            ) : null}
          </div>
        </div>
      </div>

      {tab === "pending" ? (
        <div className={cx("tasks-merge-wrap", mergeBoxEmpty && "is-empty")}>
          {autoMergeUnavailable ? (
            <div className="tasks-auto-merge-compact tasks-inline-unavailable" role="status">
              <span>{t("tasks.autoMergeUnavailableInline")}</span>
              <Button size="sm" variant="secondary" onClick={onRetryLoad}>
                {t("common.retry")}
              </Button>
            </div>
          ) : null}
          <AutoMergeTodos
            items={showAutoMerge && !autoMergeUnavailable ? autoMergeTodos : []}
            onRefresh={refreshAutoMerge}
            compact
          />
        </div>
      ) : null}
      </div>

      <div className="tasks-panel-foot">
        <div className="tasks-foot-summary">
          <span className="tasks-foot-tab">{tabLabel}</span>
          <span className="tnum">{countLabel}</span>
        </div>
        <span className="tasks-foot-scope" title={scopeText}>
          {scopeText}
        </span>
        {tab === "history" && filters.result !== "recentFailed" && center.historyHasMore ? (
          <div className="tasks-foot-action">
            {historyLimit < historyMax ? (
              <Button
                size="sm"
                variant="secondary"
                disabled={loadingMore}
                onClick={onLoadMore}
              >
                {loadingMore ? t("tasks.loadingMore") : t("tasks.loadMore")}
              </Button>
            ) : (
              <span className="tasks-history-max">
                {t("tasks.historyMax", { n: historyMax })}
              </span>
            )}
          </div>
        ) : null}
      </div>
    </section>
  );
}
