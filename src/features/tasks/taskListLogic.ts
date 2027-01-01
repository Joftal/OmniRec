import type { TFunction } from "i18next";
import type { AutoMergeItem } from "../../lib/ipc";
import type { Incident } from "../../lib/bindings/Incident";
import type { RecordingInfo } from "../../lib/bindings/RecordingInfo";
import type { RunRoom } from "../../lib/bindings/RunRoom";
import type { RunView } from "../../lib/bindings/RunView";
import type { TaskCenter } from "../../lib/bindings/TaskCenter";
import type { TaskEventHit } from "../../lib/bindings/TaskEventHit";
import type { TaskView } from "../../lib/bindings/TaskView";
import {
  cancelModeOf,
  retryableTaskAllowed,
} from "./taskDetail.ts";
import {
  nonNegativeCount,
  roomSnapshot,
} from "./platformOverviewModel.ts";
import { sanitizeDisplayText } from "../../lib/describeError.ts";
import { formatTaskFailureDisplay } from "./taskEventText.ts";

export type TaskTab = "running" | "queued" | "pending" | "history";
export type SortDir = "asc" | "desc";
export type SortState = { key: string; dir: SortDir };
export type SortMap = Record<TaskTab, SortState>;
export type HistoryResult =
  | "all"
  | "done"
  | "partial"
  | "failed"
  | "cancelled"
  | "interrupted"
  | "recentFailed";
export type PendingKind = "all" | "failure" | "incident" | "suggestion";
export type RunResultKey = "done" | "partial" | "failed" | "cancelled" | "interrupted" | "other";
export type PlatformLabel = (platform: string) => string;

export type ListFilters = {
  query: string;
  platform: string | null;
  roomId: string | null;
  kind: string;
  result: HistoryResult;
  recordingsOnly: boolean;
};

export const DEFAULT_FILTERS: ListFilters = {
  query: "",
  platform: null,
  roomId: null,
  kind: "all",
  result: "all",
  recordingsOnly: false,
};

export const DEFAULT_SORTS: SortMap = {
  running: { key: "startedAt", dir: "desc" },
  queued: { key: "wait", dir: "desc" },
  pending: { key: "at", dir: "desc" },
  history: { key: "endedAt", dir: "desc" },
};

export function createDefaultSorts(): SortMap {
  return {
    running: { ...DEFAULT_SORTS.running },
    queued: { ...DEFAULT_SORTS.queued },
    pending: { ...DEFAULT_SORTS.pending },
    history: { ...DEFAULT_SORTS.history },
  };
}

export const TASK_TABS: readonly TaskTab[] = ["running", "queued", "pending", "history"];

/** 与任务列表「进行中」一致：排队中的 Run 单独归入排队页签。 */
export const LIST_ACTIVE_STATES = new Set(["recording", "running", "finalizing"]);

export const TASK_KINDS = [
  "record",
  "remux",
  "burn",
  "merge",
  "post",
  "finalize",
  "danmaku",
] as const;

export function normalizeQuery(value: string | null | undefined): string {
  return String(value ?? "").trim().toLowerCase();
}

export function isActiveRun(run: Pick<RunView, "state">): boolean {
  return LIST_ACTIVE_STATES.has(run.state);
}

/** 平台录制数对应的实际录制场次：排除仅处于开录中的占位。 */
export function isActualRecordingRun(run: Pick<RunView, "state" | "stage">): boolean {
  return run.state === "recording" && run.stage !== "starting";
}

/** 任务中心额外关联场次：未包含在普通 history 分页内的近 24h 失败或待处理 Run。 */
export function attentionRunsOf(center: TaskCenter): RunView[] {
  return Array.isArray(center.attentionRuns) ? center.attentionRuns : [];
}

function dedupeRuns(runs: readonly RunView[]): RunView[] {
  const seen = new Set<string>();
  const out: RunView[] = [];
  for (const run of runs) {
    if (!run || seen.has(run.id)) continue;
    seen.add(run.id);
    out.push(run);
  }
  return out;
}

/** 完整可定位清单：进行中 + 普通历史 + 分页外 attentionRuns，按 id 去重。 */
export function allLocationRuns(center: TaskCenter): RunView[] {
  return dedupeRuns([...center.running, ...center.history, ...attentionRunsOf(center)]);
}

/** 历史页 recentFailed 视图用：普通 history 与分页外关联场次按 id 去重。 */
export function historyWithAttention(center: TaskCenter): RunView[] {
  return dedupeRuns([...center.history, ...attentionRunsOf(center)]);
}

/** 历史页当前视图是否存在真实记录；不能用近期失败筛选总数充当全库基数。 */
export function historyRecordCount(
  center: TaskCenter,
  result: Pick<ListFilters, "result">["result"] | "all",
): number {
  if (result !== "recentFailed") return center.history.length;
  const recentFailures = recentFailureCount(historyWithAttention(center), {
    platform: null,
    roomId: null,
  });
  if (center.history.length === 0 && recentFailures === 0) return 0;
  return Math.max(center.history.length, recentFailures);
}

/** 房间筛选标签：优先当前房间快照，再回退任务行房间信息，均缺失时返回 null，绝不展示内部 ID。 */
export function roomFilterLabel(
  roomId: string | null | undefined,
  views: IncidentRoomViewSource,
  runs: readonly RunView[],
): string | null {
  const id = typeof roomId === "string" ? roomId.trim() : "";
  if (!id) return null;
  const viewRoom = views?.[id]?.room;
  if (viewRoom && viewRoom.id === id) {
    const label = viewRoom.hostName?.trim() || viewRoom.title?.trim() || viewRoom.roomKey?.trim();
    if (label) return label;
  }
  for (const run of runs) {
    const room = run.room;
    if (!room || room.id !== id) continue;
    const label = room.hostName?.trim() || room.title?.trim() || room.roomKey?.trim();
    if (label) return label;
  }
  return null;
}

const attentionOnlyIdsCache = new WeakMap<TaskCenter, Set<string>>();

function attentionOnlyIds(center: TaskCenter): Set<string> {
  const cached = attentionOnlyIdsCache.get(center);
  if (cached) return cached;
  const stable = new Set<string>();
  for (const run of center.running) stable.add(run.id);
  for (const run of center.history) stable.add(run.id);
  const ids = new Set<string>();
  for (const run of attentionRunsOf(center)) {
    if (!stable.has(run.id)) ids.add(run.id);
  }
  attentionOnlyIdsCache.set(center, ids);
  return ids;
}

/** 仅展示已加载且未在历史分页外的额外失败场次时，判断一条 Run 是否只属于 attentionRuns。 */
export function isAttentionOnlyRun(run: Pick<RunView, "id">, center: TaskCenter): boolean {
  return attentionOnlyIds(center).has(run.id);
}

export function splitListing(center: TaskCenter) {
  return {
    active: center.running.filter(isActiveRun),
    queued: center.running.filter((run) => run.state === "queued"),
    history: center.history,
  };
}

export function tabCounts(center: TaskCenter, todoCount: number): Record<TaskTab, number> {
  const listing = splitListing(center);
  return {
    running: listing.active.length,
    queued: listing.queued.length,
    pending: center.incidents.length + Math.max(0, todoCount),
    history: listing.history.length,
  };
}

/**
 * 全局五项汇总：房间/确认在播/录制按现有注册平台逐项加总，与平台概览一致；
 * 待处理 = 现有异常 + 自动合并待办。近 24 小时失败保留独立入口，不与待处理相加。
 */
export function summaryCounts(center: TaskCenter, todoCount: number) {
  const rooms = platformRoomMetricSummary(center);
  return {
    authOk: center.platforms.filter((platform) => platform.auth === "ok").length,
    connected: center.platforms.length,
    rooms: rooms.rooms,
    live: rooms.live,
    recording: rooms.recording,
    pending: center.incidents.length + Math.max(0, todoCount),
  };
}

/** 顶部监控房间口径：四类互斥房态相加等于房间总数，录制数取平台快照合计。 */
export function platformRoomMetricSummary(center: TaskCenter) {
  let rooms = 0;
  let live = 0;
  let offline = 0;
  let unknown = 0;
  let paused = 0;
  let recording = 0;
  let hasRoomStates = false;
  for (const platform of center.platforms) {
    const snapshot = roomSnapshot(platform);
    if (snapshot.states) hasRoomStates = true;
    const counts = snapshot.counts;
    rooms += counts.total;
    live += counts.live;
    offline += counts.offline;
    unknown += counts.unknown;
    paused += counts.paused;
    recording += nonNegativeCount(platform.recording);
  }
  if (!hasRoomStates) {
    // 旧绑定没有 roomStates 时保留全局 summary 口径以兼容旧快照；
    // 有逐房快照后完全按现有注册平台加总，与平台概览逐行一致。
    rooms = nonNegativeCount(center.summary?.rooms ?? rooms);
    live = Math.min(nonNegativeCount(center.summary?.live ?? live), rooms);
    recording = nonNegativeCount(center.summary?.recording ?? recording);
    paused = Math.min(paused, Math.max(0, rooms - live));
    unknown = Math.min(unknown, Math.max(0, rooms - live - paused));
    offline = Math.max(0, rooms - live - paused - unknown);
  }
  return { rooms, live, offline, unknown, paused, recording };
}

/** 平台账号/确认在播/暂不可确认房间的全局指标口径。 */
export function platformMetricSummary(center: TaskCenter) {
  const legacyUnconfirmed = new Set<string>();
  let statePending = 0;
  let legacyPaused = 0;
  let authOk = 0;
  let authExpired = 0;
  let authSuspended = 0;
  let authNone = 0;
  let authUnknown = 0;
  for (const platform of center.platforms) {
    if (platform.auth === "ok") authOk += 1;
    else if (platform.auth === "suspended") authSuspended += 1;
    else if (platform.auth === "expired") authExpired += 1;
    else if (platform.auth === "none") authNone += 1;
    else authUnknown += 1;
    const snapshot = roomSnapshot(platform);
    if (snapshot.states) {
      statePending += snapshot.counts.unknown;
    } else {
      legacyPaused += snapshot.counts.paused;
      for (const roomId of platform.unconfirmedRoomIds ?? []) {
        if (typeof roomId === "string" && roomId) legacyUnconfirmed.add(roomId);
      }
    }
  }
  const connected = center.platforms.length;
  return {
    connected,
    authOk,
    authExpired,
    authSuspended,
    authNone,
    authUnknown,
    authKnown: connected - authUnknown,
    // 旧快照的 unconfirmedRoomIds 包含暂停房间，按暂停数扣除，待确认与暂停互斥。
    unconfirmedRooms: statePending + Math.max(0, legacyUnconfirmed.size - legacyPaused),
  };
}

/** 账号 KPI：只用已知账号状态的平台作分母，未知不按“0 已登录”显示。 */
export function accountMetricDisplay(
  metrics: Pick<
    ReturnType<typeof platformMetricSummary>,
    "authOk" | "authExpired" | "authSuspended" | "authKnown"
  >,
): { value: string; tone: "neutral" | "ok" | "warn" } {
  const known = Math.max(0, metrics.authKnown);
  if (known === 0) return { value: "—", tone: "neutral" };
  return {
    value: `${metrics.authOk} / ${known}`,
    tone:
      metrics.authExpired > 0 || metrics.authSuspended > 0
        ? "warn"
        : metrics.authOk === known
          ? "ok"
          : "neutral",
  };
}

/** 已知部分计数时的不完整待处理显示：有已知项用 N+，一项已确认都没有时显示 —。 */
export function incompletePendingLabel(known: number): string {
  const count = Number.isFinite(known) ? Math.max(0, Math.trunc(known)) : 0;
  return count > 0 ? `${count}+` : "—";
}

/** 任务、事件筛选及平台入口只接受 center.platforms 中的真实平台。 */
export function knownPlatformIds(center: TaskCenter): string[] {
  const seen = new Set<string>();
  for (const platform of center.platforms) {
    const value = typeof platform.platform === "string" ? platform.platform.trim() : "";
    if (value) seen.add(value);
  }
  return [...seen];
}

export function normalizePlatformFilter(
  platform: string | null | undefined,
  center: TaskCenter,
): string | null {
  if (!platform) return null;
  return knownPlatformIds(center).includes(platform) ? platform : null;
}

/** 未知历史平台的回退可读名称：避免显示未翻译的平台 key。 */
export function fallbackPlatformLabel(
  platform: string | null | undefined,
  translated: string | null | undefined,
): string {
  if (!platform) return "—";
  return translated && translated !== `platformName.${platform}` ? translated : platform;
}

export function showRecordingsFilters(platform: string): ListFilters {
  return {
    query: "",
    platform,
    roomId: null,
    kind: "all",
    result: "all",
    recordingsOnly: true,
  };
}

export function runResult(run: Pick<RunView, "state">): RunResultKey {
  switch (run.state) {
    case "done":
      return "done";
    case "partial":
      return "partial";
    case "failed":
      return "failed";
    case "cancelled":
      return "cancelled";
    case "interrupted":
    case "aborted":
      return "interrupted";
    default:
      return "other";
  }
}

export function matchesHistoryResult(
  run: Pick<RunView, "state" | "failedRecently">,
  result: HistoryResult,
): boolean {
  if (result === "all") return true;
  if (result === "recentFailed") return run.failedRecently === true;
  return runResult(run) === result;
}

export function runKinds(run: RunView, tab?: TaskTab): string[] {
  const kinds = new Set<string>();
  if (tab === "queued") {
    for (const task of run.tasks) {
      if (task.state === "queued" && task.kind) kinds.add(task.kind);
    }
    return [...kinds];
  }
  if (tab === "running") {
    const active = run.tasks.filter((task) => task.state === "running" || task.state === "queued");
    if (active.length > 0) {
      for (const task of active) if (task.kind) kinds.add(task.kind);
      // 只有真实录制状态仍需保留 record 来源；后处理/烧录/收尾活动任务不得回填已结束的来源。
      if (run.state === "recording") kinds.add("record");
      return [...kinds];
    }
    // 无活动子任务的兼容遗留行仍按录制来源筛选；不把 mediaKind 的合并来源无条件带入。
    kinds.add("record");
    return [...kinds];
  }
  for (const task of run.tasks) if (task.kind) kinds.add(task.kind);
  if (run.mediaKind === "recording") kinds.add("record");
  if (run.mediaKind === "merge") kinds.add("merge");
  return [...kinds];
}

export function runMatchesKind(run: RunView, kind: string, tab?: TaskTab): boolean {
  return kind === "all" || runKinds(run, tab).includes(kind);
}

function runSearchText(run: RunView, platformLabel: PlatformLabel): string {
  const parts: Array<string | null | undefined> = [
    run.id,
    run.room?.id,
    run.room?.platform,
    run.room?.platform ? platformLabel(run.room.platform) : null,
    run.room?.roomKey,
    run.room?.hostName,
    run.room?.title,
    run.quality,
    run.stage,
    run.state,
  ];
  for (const task of run.tasks) {
    parts.push(
      task.title ? sanitizeDisplayText(task.title) : null,
      task.detail ? sanitizeDisplayText(task.detail) : null,
      task.message ? sanitizeDisplayText(task.message) : null,
      task.kind,
      task.stage,
    );
    if (task.clipIndex != null) parts.push(String(task.clipIndex));
  }
  return normalizeQuery(parts.filter(Boolean).join(" "));
}

function matchesBaseRun(
  run: RunView,
  tab: TaskTab | undefined,
  filters: ListFilters,
  platformLabel: PlatformLabel,
): boolean {
  if (filters.platform && run.room?.platform !== filters.platform) return false;
  if (filters.roomId && run.room?.id !== filters.roomId) return false;
  if (!runMatchesKind(run, filters.kind, tab)) return false;
  const query = normalizeQuery(filters.query);
  if (query && !runSearchText(run, platformLabel).includes(query)) return false;
  if (tab === "running" && filters.recordingsOnly && !isActualRecordingRun(run)) return false;
  return true;
}

export function filterRuns(
  runs: readonly RunView[],
  tab: Exclude<TaskTab, "pending">,
  filters: ListFilters,
  platformLabel: PlatformLabel = (platform) => platform,
): RunView[] {
  return runs.filter((run) => {
    if (!matchesBaseRun(run, tab, filters, platformLabel)) return false;
    if (tab === "history" && !matchesHistoryResult(run, filters.result)) return false;
    return true;
  });
}

export type SelectionAutoCloseReason = "missing" | "filtered";

/**
 * 当前打开的详情自动关闭原因：
 * - 任务从最新快照消失（missing）需要清理平台返回引用并归还键盘焦点；
 * - 用户筛选变化导致不再匹配（filtered）只清理状态，不抢筛选控件焦点。
 */
export function selectionAutoCloseReason(
  selectedId: string | null,
  selectedExists: boolean,
  filters: Pick<ListFilters, "platform" | "roomId">,
  selectedRoom: Pick<RunRoom, "id" | "platform"> | null | undefined,
): SelectionAutoCloseReason | null {
  if (!selectedId) return null;
  if (!selectedExists) return "missing";
  if (
    (filters.platform && selectedRoom?.platform !== filters.platform) ||
    (filters.roomId && selectedRoom?.id !== filters.roomId)
  ) {
    return "filtered";
  }
  return null;
}

/** 仅在任务于刷新中消失时归还平台焦点；主动筛选关闭不抢焦点。 */
export function selectionAutoCloseReturnsPlatformFocus(
  reason: SelectionAutoCloseReason,
): boolean {
  return reason === "missing";
}

/** 平台详情返回焦点：优先匹配原平台行，平台未知或已不存在时回退首行。 */
export function platformReturnFocusRow<
  T extends { dataset: { platformRow?: string | null } },
>(rows: readonly T[], platform: string | null): T | undefined {
  return (
    (platform ? rows.find((row) => row.dataset.platformRow === platform) : undefined) ?? rows[0]
  );
}

export function validQueuedAt(value: number | null | undefined): number | null {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : null;
}

export function queuedAtOf(run: RunView): number | null {
  const task = run.tasks.find((item) => item.state === "queued");
  return validQueuedAt(task?.queuedAt);
}

/** 仅使用真实入队时间；缺少 queuedAt 时返回 null，不拿 startedAt 冒充。 */
export function queuedWaitSeconds(run: RunView, now: number): number | null {
  const queuedAt = queuedAtOf(run);
  return queuedAt == null ? null : Math.max(0, now - queuedAt);
}

function statusSortRank(run: RunView): number {
  if (run.state === "recording") return 0;
  if (run.state === "running") return 1;
  if (run.state === "finalizing") return 2;
  if (run.state === "queued") return 3;
  return 4;
}

function outcomeSortRank(run: RunView): number {
  switch (runResult(run)) {
    case "failed":
      return 0;
    case "partial":
      return 1;
    case "interrupted":
      return 2;
    case "cancelled":
      return 3;
    case "done":
      return 4;
    default:
      return 5;
  }
}

const DESC_DEFAULT_KEYS = new Set(["startedAt", "bytes", "wait", "endedAt", "at", "durationMs"]);

export function nextSort(current: SortState, key: string): SortState {
  if (current.key === key) return { key, dir: current.dir === "asc" ? "desc" : "asc" };
  return { key, dir: DESC_DEFAULT_KEYS.has(key) ? "desc" : "asc" };
}

function compareText(a: string, b: string): number {
  return a.localeCompare(b, "zh-Hans-CN", { sensitivity: "base", numeric: true });
}

export function sortRuns(
  runs: readonly RunView[],
  tab: Exclude<TaskTab, "pending">,
  sort: SortState,
  _platformLabel: PlatformLabel = (platform) => platform,
  now = 0,
): RunView[] {
  const dir = sort.dir === "asc" ? 1 : -1;
  const valueOf = (run: RunView): string | number | null => {
    switch (sort.key) {
      case "host":
        return (run.room?.hostName || run.room?.title || "").toLowerCase();
      case "status":
        return statusSortRank(run);
      case "outcome":
        return outcomeSortRank(run);
      case "wait":
        return queuedWaitSeconds(run, now);
      case "bytes":
        return Number(run.bytes) || 0;
      case "endedAt":
        return Number(run.endedAt) || 0;
      case "durationMs":
        return Number(run.durationMs) || 0;
      case "startedAt":
        return Number(run.startedAt) || 0;
      default:
        return Number(run.startedAt) || 0;
    }
  };
  return [...runs].sort((a, b) => {
    const va = valueOf(a);
    const vb = valueOf(b);
    // 缺少等待时间的排队项始终排在已知时间之后。
    if (va == null || vb == null) {
      if (va == null && vb == null) return compareText(a.id, b.id) * dir;
      return va == null ? 1 : -1;
    }
    let cmp =
      typeof va === "string" && typeof vb === "string"
        ? compareText(va, vb)
        : Number(va) - Number(vb);
    if (cmp === 0) {
      if (tab === "history") cmp = (Number(a.endedAt) || 0) - (Number(b.endedAt) || 0);
      else if (tab === "queued") {
        const qa = queuedAtOf(a);
        const qb = queuedAtOf(b);
        cmp = (qa ?? 0) - (qb ?? 0);
      } else cmp = (Number(a.startedAt) || 0) - (Number(b.startedAt) || 0);
      if (cmp === 0) cmp = compareText(a.id, b.id);
    }
    return cmp * dir;
  });
}

export function pendingKindOfIncident(incident: Pick<Incident, "code">): "failure" | "incident" {
  return incident.code === "task_failed" || incident.code === "record_failed"
    ? "failure"
    : "incident";
}

/** 待处理“类型”列与筛选共用的可见类型文案键。 */
export function incidentTypeKey(
  incident: Pick<Incident, "code" | "scope">,
  task?: Pick<TaskView, "kind"> | null,
): string {
  if (incident.code === "task_failed") {
    return task?.kind === "merge" ? "tasks.incidentMergeFailed" : "tasks.incidentTaskFailed";
  }
  if (incident.code === "record_failed") return "tasks.incidentRecordFailed";
  if (incident.code === "monitor_backoff") return "tasks.incidentMonitorBackoffType";
  if (incident.scope === "system") return "tasks.pendingTypeSystem";
  return "tasks.pendingTypeIncident";
}

export type IncidentRoomViewSource = Readonly<
  Record<string, { room?: RunRoom | null } | null | undefined>
> | null | undefined;

function roomText(value: unknown): string {
  return typeof value === "string" ? value : "";
}

/** 事件房间归属必须同时匹配 roomId 与已知平台，缺一不可靠的线索时拒绝误配。 */
export function incidentRoomMatches(
  incident: Pick<Incident, "roomId" | "platform">,
  room: Pick<RunRoom, "id" | "platform"> | null | undefined,
): boolean {
  if (!room || typeof room.id !== "string" || typeof room.platform !== "string") return false;
  const roomId = typeof incident.roomId === "string" ? incident.roomId.trim() : "";
  const platform = typeof incident.platform === "string" ? incident.platform.trim() : "";
  if (roomId && room.id !== roomId) return false;
  if (platform && room.platform !== platform) return false;
  return true;
}

/** 仅按 incident.roomId + platform 从现有房间快照匹配主播、房号和标题，不读取其它场次 Run。 */
export function incidentRoomFromViews(
  incident: Pick<Incident, "roomId" | "platform">,
  views: IncidentRoomViewSource,
): RunRoom | null {
  const roomId = typeof incident.roomId === "string" ? incident.roomId.trim() : "";
  if (!roomId || !views) return null;
  const view = views[roomId];
  const room = view?.room;
  if (!room || !incidentRoomMatches(incident, room)) return null;
  return {
    id: room.id,
    platform: room.platform,
    roomKey: roomText(room.roomKey),
    hostName: roomText(room.hostName),
    title: roomText(room.title),
    avatarUrl: typeof room.avatarUrl === "string" && room.avatarUrl ? room.avatarUrl : null,
    isLive: room.isLive === true,
  };
}

/** 房间展示信息优先当前快照，快照缺失时才使用已确认同房同平台的 Run 记录。 */
export function resolveIncidentRoom(
  incident: Pick<Incident, "roomId" | "platform">,
  views: IncidentRoomViewSource,
  run?: Pick<RunView, "room"> | null,
): RunRoom | null {
  const fromViews = incidentRoomFromViews(incident, views);
  if (fromViews) return fromViews;
  const room = run?.room ?? null;
  return room && incidentRoomMatches(incident, room) ? room : null;
}

/**
 * 为待处理事件定位明确关联的 Run：
 * - 任务事件只按 taskId 匹配，并拒绝房间/平台不符的历史场次；
 * - 录制失败只按 record:<sessionId> 精确匹配对应会话，不按房间粗略挂到别的场次；
 * - monitor_backoff 没有任务/场次关联，只使用当前房间快照。
 */
export function findIncidentRun(incident: Incident, runs: readonly RunView[]): RunView | undefined {
  const roomId = typeof incident.roomId === "string" ? incident.roomId.trim() : "";
  const platform = typeof incident.platform === "string" ? incident.platform.trim() : "";
  const roomMatches = (run: RunView): boolean => {
    if (roomId && run.room?.id !== roomId) return false;
    if (platform && run.room?.platform !== platform) return false;
    return true;
  };
  if (incident.taskId) {
    const run = runs.find((item) =>
      Array.isArray(item.tasks) && item.tasks.some((task) => task.id === incident.taskId),
    );
    return run && roomMatches(run) ? run : undefined;
  }
  if (incident.code === "record_failed") {
    const prefix = "record:";
    const sessionId = incident.id.startsWith(prefix) ? incident.id.slice(prefix.length) : "";
    if (!sessionId) return undefined;
    const run = runs.find(
      (item) =>
        item.id === `session:${sessionId}` ||
        (Array.isArray(item.clips) && item.clips.some((clip) => clip.sessionId === sessionId)) ||
        (Array.isArray(item.tasks) && item.tasks.some((task) => task.sessionId === sessionId)),
    );
    return run && roomMatches(run) ? run : undefined;
  }
  return undefined;
}

/**
 * monitor_backoff 的后端 detail 实际是 status.last_outcome 令牌（failed / throttled / retry /
 * paused / unknown，可能已被后端本地化）；逐项映射为明确文案，不把所有退避都说成连续失败。
 */
export function monitorBackoffDetailKey(detail: string | null | undefined): string | null {
  if (typeof detail !== "string") return null;
  const normalized = detail.trim().toLowerCase();
  switch (normalized) {
    case "failed":
    case "失败":
    case "检查失败":
    case "平台检查失败":
      return "tasks.incidentMonitorBackoffFailed";
    case "throttled":
    case "限流":
    case "限流中":
    case "检查限流":
    case "平台检查限流":
      return "tasks.incidentMonitorBackoffThrottled";
    case "retry":
    case "重试":
    case "等待重试":
      return "tasks.incidentMonitorBackoffRetry";
    case "paused":
    case "暂停":
    case "已暂停":
    case "网络暂停":
    case "网络诊断暂停":
      return "tasks.incidentMonitorBackoffPaused";
    case "unknown":
    case "未知":
    case "待确认":
    case "检查结果未知":
    case "结果未知":
    case "ok":
    case "stale":
      return "tasks.incidentMonitorBackoffUnknown";
    default:
      // 短 ASCII 令牌（如未知后端枚举）不直接显示原始英文。
      if (/^[a-z][a-z0-9 _-]{0,31}$/i.test(normalized)) {
        return "tasks.incidentMonitorBackoffUnknown";
      }
      return null;
  }
}

export type IncidentDetailContext = {
  action?: string | null;
  retryAllowed?: boolean;
  accountAllowed?: boolean;
  hasRun?: boolean;
  taskKind?: string | null;
  postMode?: string | null;
  platform?: string | null;
  roomId?: string | null;
  surface?: "pending" | "history" | "drawer" | "media";
};

const QR_SUPPORTED_PLATFORMS = new Set(["bilibili", "douyu", "huya"]);

/** 只有支持扫码的平台才引导“重新扫码”，其余平台（如抖音）仅引导更新 Cookie。 */
export function platformSupportsQr(platform: string | null | undefined): boolean {
  const id = (platform ?? "").trim().toLowerCase();
  return id ? QR_SUPPORTED_PLATFORMS.has(id) : true;
}

export type IncidentDetailParts = {
  summary: string;
  actionHint: string | null;
  fullText: string;
};

function formatIncidentBytes(raw: string | null | undefined): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!/^\d+$/.test(trimmed)) return null;
  const bytes = Number(trimmed);
  if (!Number.isFinite(bytes) || bytes < 0) return null;
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let index = 0;
  while (value >= 1024 && index < units.length - 1) {
    value /= 1024;
    index += 1;
  }
  return `${value >= 100 || index === 0 ? Math.round(value) : value.toFixed(1)} ${units[index]}`;
}

function joinIncidentSummary(
  summary: string,
  hint: string | null,
  lang?: string | null,
): string {
  if (!hint) return summary;
  const english = (lang ?? "").trim().toLowerCase().startsWith("en");
  const endsWithPunct = /[。！？.!?]$/.test(summary);
  const sep = endsWithPunct ? (english ? " " : "") : english ? ". " : "。";
  return `${summary}${sep}${hint}`;
}

/** 待处理事项详情列的结构化说明与下一步建议；渲染与搜索共用同一套规则。 */
export function incidentDetailParts(
  incident: Pick<Incident, "code" | "detail"> & { action?: string | null; roomId?: string | null; platform?: string | null },
  translate: (key: string, params?: Record<string, string>) => string,
  localizeMessage: (detail: string | null | undefined) => string | null,
  context?: IncidentDetailContext,
  lang?: string | null,
): IncidentDetailParts | null {
  const action = context?.action ?? incident.action ?? null;
  if (incident.code === "login_expired") {
    const supportsQr = platformSupportsQr(context?.platform ?? incident.platform);
    const summary = translate("tasks.incidentLoginExpiredDetail");
    const actionHint = (context?.platform ?? incident.platform) === "soop" ? translate("soop.loginError") :
      context?.accountAllowed === false
        ? translate(
            supportsQr
              ? "tasks.incidentLoginExpiredHintNoAction"
              : "tasks.incidentLoginExpiredHintCookieOnlyNoAction",
          )
        : translate(
            supportsQr
              ? "tasks.incidentLoginExpiredHint"
              : "tasks.incidentLoginExpiredHintCookieOnly",
          );
    return { summary, actionHint, fullText: joinIncidentSummary(summary, actionHint, lang) };
  }
  if (incident.code === "ffmpeg_missing") {
    const summary = translate("tasks.incidentFfmpegMissingDetail");
    const actionHint = translate("tasks.incidentFfmpegMissingHint");
    return { summary, actionHint, fullText: joinIncidentSummary(summary, actionHint, lang) };
  }
  if (incident.code === "disk_low") {
    const free = formatIncidentBytes(incident.detail);
    const summary = free
      ? translate("tasks.incidentDiskLowDetailSpace", { free })
      : translate("tasks.incidentDiskLowDetail");
    const actionHint = translate("tasks.incidentDiskLowHint");
    return { summary, actionHint, fullText: joinIncidentSummary(summary, actionHint, lang) };
  }
  if (incident.code === "monitor_backoff") {
    const backoffKey = monitorBackoffDetailKey(incident.detail);
    const rawDetail = backoffKey
      ? translate(backoffKey)
      : typeof incident.detail === "string" && incident.detail.trim()
        ? incident.detail
        : translate("tasks.incidentMonitorBackoffDetail");
    const summary = localizeMessage(rawDetail) ?? rawDetail;
    const isPaused = backoffKey === "tasks.incidentMonitorBackoffPaused";
    const isRetryDeferred = backoffKey === "tasks.incidentMonitorBackoffRetry";
    const canOpenRoom = action === "open_room" && (context?.roomId ?? incident.roomId) != null;
    const hintKey = isPaused
      ? canOpenRoom
        ? "tasks.incidentMonitorBackoffPausedHintOpenRoom"
        : "tasks.incidentMonitorBackoffPausedHint"
      : isRetryDeferred
        ? canOpenRoom
          ? "tasks.incidentMonitorBackoffRetryHintOpenRoom"
          : "tasks.incidentMonitorBackoffRetryHint"
        : canOpenRoom
          ? "tasks.incidentMonitorBackoffHintOpenRoom"
          : "tasks.incidentMonitorBackoffHint";
    const actionHint = translate(hintKey);
    return { summary, actionHint, fullText: joinIncidentSummary(summary, actionHint, lang) };
  }
  if (incident.code === "task_failed" || incident.code === "record_failed") {
    const localized = localizeMessage(incident.detail);
    const failure = formatTaskFailureDisplay(
      localized ?? incident.detail,
      {
        action,
        retryAllowed: context?.retryAllowed === true,
        taskKind: context?.taskKind ?? null,
        postMode: context?.postMode ?? null,
        incidentCode: incident.code,
        hasRun: context?.hasRun === true,
        surface: context?.surface ?? "pending",
      },
      translate,
      lang,
    );
    return {
      summary: failure.summary,
      actionHint: failure.actionHint,
      fullText: failure.fullText,
    };
  }
  const text = localizeMessage(incident.detail);
  if (text == null || !text.trim()) return null;
  return { summary: text, actionHint: null, fullText: text };
}

/** 待处理事项详情列的可见本地化文本；搜索与渲染共用同一份规则。 */
export function incidentDetailText(
  incident: Pick<Incident, "code" | "detail"> & { action?: string | null; roomId?: string | null },
  translate: (key: string, params?: Record<string, string>) => string,
  localizeMessage: (detail: string | null | undefined) => string | null,
  context?: IncidentDetailContext,
  lang?: string | null,
): string | null {
  return incidentDetailParts(incident, translate, localizeMessage, context, lang)?.fullText ?? null;
}

export type IncidentDisplayInfo = {
  incidentId: string;
  run: RunView | undefined;
  task: TaskView | undefined;
  room: RunRoom | null;
  baseTitle: string;
  heading: string;
  detail: string | null;
  typeLabel: string;
  platform: string | null;
  /** 原始字段、房间/平台与可见本地化标题、类型、详情、退避原因的合并检索文本。 */
  searchText: string;
};

export type IncidentPresentationContext = {
  views?: IncidentRoomViewSource;
  runs?: readonly RunView[];
  incidentTitle?: (
    incident: Incident,
    run: RunView | undefined,
    room: RunRoom | null | undefined,
  ) => string;
  incidentDetail?: (incident: Incident, context?: IncidentDetailContext) => string | null;
  translate?: (key: string, params?: Record<string, string>) => string;
  platformLabel?: PlatformLabel;
  /** 可跳转账号设置的真实平台集合。 */
  accountPlatforms?: ReadonlySet<string>;
};

type IncidentRunIndex = {
  byTaskId: Map<string, RunView>;
  bySessionId: Map<string, RunView>;
};

function buildIncidentRunIndex(runs: readonly RunView[]): IncidentRunIndex {
  const byTaskId = new Map<string, RunView>();
  const bySessionId = new Map<string, RunView>();
  for (const run of runs) {
    if (!run) continue;
    const addSession = (sessionId: string | null | undefined) => {
      if (sessionId && !bySessionId.has(sessionId)) bySessionId.set(sessionId, run);
    };
    for (const task of Array.isArray(run.tasks) ? run.tasks : []) {
      if (task?.id && !byTaskId.has(task.id)) byTaskId.set(task.id, run);
    }
    if (run.id.startsWith("session:")) addSession(run.id.slice("session:".length));
    for (const clip of Array.isArray(run.clips) ? run.clips : []) addSession(clip?.sessionId);
    for (const task of Array.isArray(run.tasks) ? run.tasks : []) addSession(task?.sessionId);
  }
  return { byTaskId, bySessionId };
}

function incidentRunMatchesRoom(incident: Incident, run: RunView): boolean {
  const roomId = typeof incident.roomId === "string" ? incident.roomId.trim() : "";
  const platform = typeof incident.platform === "string" ? incident.platform.trim() : "";
  if (roomId && run.room?.id !== roomId) return false;
  if (platform && run.room?.platform !== platform) return false;
  return true;
}

/** 与 findIncidentRun 相同的精确归属规则，但用按任务/场次建立的索引避免逐条全量扫描。 */
function findIncidentRunIndexed(
  incident: Incident,
  index: IncidentRunIndex,
): RunView | undefined {
  if (incident.taskId) {
    const run = index.byTaskId.get(incident.taskId);
    return run && incidentRunMatchesRoom(incident, run) ? run : undefined;
  }
  if (incident.code === "record_failed") {
    const prefix = "record:";
    const sessionId = incident.id.startsWith(prefix) ? incident.id.slice(prefix.length) : "";
    if (!sessionId) return undefined;
    const run = index.bySessionId.get(sessionId);
    return run && incidentRunMatchesRoom(incident, run) ? run : undefined;
  }
  return undefined;
}

/**
 * 待处理列表按稳定输入一次性预计算每条事项的定位结果、可见标题/详情/类型与检索文本：
 * - 过滤、标题排序与渲染共用同一份结果，避免每次比较或渲染全量扫描所有场次；
 * - 房间与平台的绑定仍经过 incidentRoomMatches / resolveIncidentRoom 校验，错配快照不进入结果。
 */
export function prepareIncidentDisplays(
  incidents: readonly Incident[],
  context: IncidentPresentationContext = {},
): Map<string, IncidentDisplayInfo> {
  const platformLabel = context.platformLabel ?? ((platform) => platform);
  const index = buildIncidentRunIndex(context.runs ?? []);
  const prepared = new Map<string, IncidentDisplayInfo>();
  for (const incident of incidents) {
    const run = findIncidentRunIndexed(incident, index);
    const room = resolveIncidentRoom(incident, context.views, run);
    const task = incident.taskId
      ? run?.tasks.find((item) => item.id === incident.taskId)
      : undefined;
    const baseTitle = context.incidentTitle
      ? context.incidentTitle(incident, run, room)
      : context.translate
        ? incidentTitleText(incident, run, room, context.translate, platformLabel)
        : incident.title || "";
    const heading = incidentDisplayHeading(room, baseTitle);
    const platform = incident.platform ?? room?.platform ?? run?.room?.platform ?? null;
    const isRetryAction =
      incident.action === "retry_finalize" ||
      incident.action === "retry_post" ||
      incident.action === "retry_burn";
    const retryAllowed = Boolean(isRetryAction && task?.sessionId && run && retryableTaskAllowed(run, task));
    const detailContext: IncidentDetailContext = {
      action: incident.action,
      retryAllowed,
      accountAllowed: context.accountPlatforms
        ? Boolean(platform && context.accountPlatforms.has(platform))
        : undefined,
      hasRun: Boolean(run),
      taskKind: task?.kind ?? null,
      postMode: task?.detail ?? null,
      platform,
      roomId: incident.roomId,
      surface: "pending",
    };
    const detail = context.incidentDetail
      ? context.incidentDetail(incident, detailContext)
      : context.translate
        ? incidentDetailText(incident, context.translate, (value) => value ?? null, detailContext)
        : (incident.detail ?? null);
    const typeLabel = context.translate ? context.translate(incidentTypeKey(incident, task)) : "";
    // 只检索该行实际可见的副标题与平台/房间元信息，避免把平台级/系统级等范围词
    // 无条件拼进所有事项导致搜任一范围词命中全表。
    const subline = context.translate
      ? incidentSublineText(
          incident,
          { heading, incidentHeading: baseTitle, room },
          context.translate,
        )
      : "";
    const roomMeta = context.translate
      ? incidentRoomMetaText(incident, { room, platform }, context.translate)
      : "";
    const parts: Array<string | null | undefined> = [
      incident.id,
      incident.title ? sanitizeDisplayText(incident.title) : null,
      incident.detail ? sanitizeDisplayText(incident.detail) : null,
      incident.code,
      incident.platform,
      incident.roomId,
      incident.platform ? platformLabel(incident.platform) : null,
      platform,
      platform ? platformLabel(platform) : null,
      run?.id,
      run?.room?.platform,
      run?.room?.roomKey,
      run?.room?.hostName,
      run?.room?.title,
      run?.room?.id,
      room?.platform,
      room?.roomKey,
      room?.hostName,
      room?.title,
      room?.id,
      baseTitle,
      heading,
      subline,
      roomMeta,
      detail,
      typeLabel,
    ];
    prepared.set(incident.id, {
      incidentId: incident.id,
      run,
      task,
      room,
      baseTitle,
      heading,
      detail,
      typeLabel,
      platform,
      searchText: normalizeQuery(parts.filter(Boolean).join(" ")),
    });
  }
  return prepared;
}

export function filterIncidents(
  incidents: readonly Incident[],
  filters: ListFilters,
  platformLabel: PlatformLabel = (platform) => platform,
  runForIncident?: (incident: Incident) => Pick<RunView, "id" | "room"> | undefined,
  displays?: ReadonlyMap<string, IncidentDisplayInfo>,
): Incident[] {
  const kind = filters.kind;
  if (kind !== "all" && kind !== "failure" && kind !== "incident") return [];
  const query = normalizeQuery(filters.query);
  return incidents.filter((incident) => {
    if (kind !== "all" && pendingKindOfIncident(incident) !== kind) return false;
    if (filters.roomId && incident.roomId !== filters.roomId) return false;
    const display = displays?.get(incident.id);
    if (display) {
      if (filters.platform && display.platform !== filters.platform) return false;
      if (query && !display.searchText.includes(query)) return false;
      return true;
    }
    const rawRun =
      query || (filters.platform && !incident.platform)
        ? runForIncident?.(incident)
        : undefined;
    const rawRoom = rawRun?.room ?? null;
    const room = rawRoom && incidentRoomMatches(incident, rawRoom) ? rawRoom : null;
    const run = rawRoom && !room ? undefined : rawRun;
    const resolvedPlatform = incident.platform ?? room?.platform ?? null;
    if (filters.platform && resolvedPlatform !== filters.platform) return false;
    if (query) {
      const haystack = normalizeQuery(
        [
          incident.id,
          incident.title,
          incident.detail,
          incident.code,
          incident.platform,
          incident.roomId,
          incident.platform ? platformLabel(incident.platform) : null,
          resolvedPlatform ? resolvedPlatform : null,
          resolvedPlatform ? platformLabel(resolvedPlatform) : null,
          run?.id,
          room?.platform,
          room?.roomKey,
          room?.hostName,
          room?.title,
          room?.id,
        ]
          .filter(Boolean)
          .join(" "),
      );
      if (!haystack.includes(query)) return false;
    }
    return true;
  });
}

export type IncidentSortContext = {
  views?: IncidentRoomViewSource;
  runs?: readonly RunView[];
  incidentTitle?: (
    incident: Incident,
    run: RunView | undefined,
    room: RunRoom | null | undefined,
  ) => string;
  translate?: (key: string, params?: Record<string, string>) => string;
  platformLabel?: PlatformLabel;
  /** TaskList 预计算的结果；存在时排序直接复用标题，不再查找场次。 */
  displays?: ReadonlyMap<string, IncidentDisplayInfo>;
};

const INCIDENT_TITLE_KEYS: Record<string, string> = {
  task_failed: "tasks.incidentTaskFailed",
  record_failed: "tasks.incidentRecordFailed",
  monitor_backoff: "tasks.incidentMonitorBackoff",
  login_expired: "tasks.incidentLoginExpired",
  ffmpeg_missing: "tasks.incidentFfmpegMissing",
  disk_low: "tasks.incidentDiskLow",
};

/** 待处理事项的本地化基础标题；列表渲染与表头排序共用同一套规则。 */
export function incidentTitleText(
  incident: Incident,
  run: RunView | undefined,
  room: RunRoom | null | undefined,
  translate: (key: string, params?: Record<string, string>) => string,
  platformLabel: PlatformLabel,
): string {
  const task = incident.taskId
    ? run?.tasks.find((item) => item.id === incident.taskId)
    : undefined;
  if (incident.code === "login_expired") {
    return translate("tasks.incidentLoginExpiredPlatform", {
      platform: platformLabel(incident.platform ?? ""),
    });
  }
  if (incident.code === "monitor_backoff" || incident.code === "record_failed") {
    const host = room?.hostName || room?.title || run?.room?.hostName;
    if (host) {
      return translate(
        incident.code === "record_failed"
          ? "tasks.incidentRecordFailedHost"
          : "tasks.incidentMonitorBackoffHost",
        { host },
      );
    }
    return translate(INCIDENT_TITLE_KEYS[incident.code] ?? "tasks.incidentUnknown");
  }
  if (incident.code === "task_failed" && task?.kind === "merge") {
    return translate("tasks.incidentMergeFailed");
  }
  return translate(INCIDENT_TITLE_KEYS[incident.code] ?? "tasks.incidentUnknown");
}

/**
 * 行首实际展示标题：优先同房快照主播名，其次直播标题、房号，最后才使用本地化事项标题。
 * 渲染与 sortIncidents 必须共用这一函数，避免排序键与可见标题脱节。
 */
export function incidentDisplayHeading(
  room: Pick<RunRoom, "hostName" | "title" | "roomKey"> | null | undefined,
  fallbackHeading: string,
): string {
  if (!room) return fallbackHeading;
  const host = typeof room.hostName === "string" ? room.hostName.trim() : "";
  const title = typeof room.title === "string" ? room.title.trim() : "";
  const key = typeof room.roomKey === "string" ? room.roomKey.trim() : "";
  return host || title || key || fallbackHeading;
}

/** 账号（platform）与系统（system）才使用平台级/系统级；其余房间相关告警即使缺少快照也降级到房间级。 */
export function incidentRoomScoped(
  incident: Pick<Incident, "roomId" | "scope">,
): boolean {
  const roomId = typeof incident.roomId === "string" ? incident.roomId.trim() : "";
  return Boolean(roomId) || (incident.scope !== "platform" && incident.scope !== "system");
}

/** 待处理行副标题的可见文案；渲染与检索预计算共用同一判定。 */
export function incidentSublineText(
  incident: Pick<Incident, "roomId" | "scope">,
  input: {
    heading: string;
    incidentHeading: string;
    room: Pick<RunRoom, "title"> | null | undefined;
  },
  translate: (key: string, params?: Record<string, string>) => string,
): string {
  if (input.room) {
    const roomTitle =
      typeof input.room.title === "string" ? input.room.title.trim() : "";
    return roomTitle && roomTitle !== input.heading ? roomTitle : input.incidentHeading;
  }
  if (incidentRoomScoped(incident)) return translate("tasks.incidentRoomMissing");
  return incident.scope === "system"
    ? translate("tasks.systemLevel")
    : translate("tasks.platformLevel");
}

/** 待处理行平台/房间元信息的可见文案；渲染与检索预计算共用同一判定。 */
export function incidentRoomMetaText(
  incident: Pick<Incident, "roomId" | "scope">,
  input: {
    room: Pick<RunRoom, "roomKey"> | null | undefined;
    platform: string | null | undefined;
  },
  translate: (key: string, params?: Record<string, string>) => string,
): string {
  const roomKey = input.room?.roomKey?.trim() ?? "";
  const roomId = typeof incident.roomId === "string" ? incident.roomId.trim() : "";
  if (roomKey) return translate("tasks.roomKeyLabel", { key: roomKey });
  if (roomId) return translate("tasks.incidentRoomId", { room: roomId });
  if (incidentRoomScoped(incident)) return translate("tasks.incidentRoomMissing");
  return input.platform
    ? translate("tasks.platformLevel")
    : translate("tasks.systemLevel");
}

function incidentSortHeading(incident: Incident, context: IncidentSortContext | undefined): string {
  if (!context) return incident.title || "";
  const prepared = context.displays?.get(incident.id);
  if (prepared) return prepared.heading;
  const run = context.runs ? findIncidentRun(incident, context.runs) : undefined;
  const room = resolveIncidentRoom(incident, context.views, run);
  let base = "";
  if (context.incidentTitle) {
    base = context.incidentTitle(incident, run, room);
  } else if (context.translate) {
    base = incidentTitleText(
      incident,
      run,
      room,
      context.translate,
      context.platformLabel ?? ((platform) => platform),
    );
  } else {
    base = incident.title || "";
  }
  return incidentDisplayHeading(room, base);
}

export function sortIncidents(
  incidents: readonly Incident[],
  sort: SortState,
  context?: IncidentSortContext,
): Incident[] {
  const dir = sort.dir === "asc" ? 1 : -1;
  // 先按每条事项预计算一次排序键（Schwartzian transform），避免比较器重复扫描场次。
  const decorated = incidents.map((incident) => ({
    incident,
    at: Number(incident.at) || 0,
    kind: pendingKindOfIncident(incident),
    heading:
      sort.key === "title" ? incidentSortHeading(incident, context).toLowerCase() : "",
  }));
  decorated.sort((a, b) => {
    let cmp = sort.key === "title" ? compareText(a.heading, b.heading) : a.at - b.at;
    if (cmp === 0) cmp = a.kind.localeCompare(b.kind) || compareText(a.incident.id, b.incident.id);
    return cmp * dir;
  });
  return decorated.map((item) => item.incident);
}

export function filterAutoMergeTodos(
  todos: readonly AutoMergeItem[],
  filters: ListFilters,
  platformLabel: PlatformLabel = (platform) => platform,
): AutoMergeItem[] {
  if (filters.kind !== "all" && filters.kind !== "suggestion") return [];
  const query = normalizeQuery(filters.query);
  return todos.filter((item) => {
    if (filters.platform && item.platform !== filters.platform) return false;
    if (filters.roomId && item.roomId !== filters.roomId) return false;
    if (query) {
      const haystack = normalizeQuery(
        [
          item.title,
          item.message,
          item.platform,
          item.platform ? platformLabel(item.platform) : null,
        ]
          .filter(Boolean)
          .join(" "),
      );
      if (!haystack.includes(query)) return false;
    }
    return true;
  });
}

export function sortAutoMergeTodos(
  todos: readonly AutoMergeItem[],
  sort: SortState,
): AutoMergeItem[] {
  // 后端待办没有独立时间字段，按时间排序时保持后端顺序，仅按事项标题排序。
  if (sort.key !== "title") return [...todos];
  const dir = sort.dir === "asc" ? 1 : -1;
  return [...todos].sort(
    (a, b) =>
      compareText((a.title || "").toLowerCase(), (b.title || "").toLowerCase()) * dir ||
      compareText(a.groupId, b.groupId),
  );
}

export function recentFailureRuns(
  history: readonly RunView[],
  filters: Pick<ListFilters, "platform" | "roomId">,
): RunView[] {
  return history.filter(
    (run) =>
      (!filters.platform || run.room?.platform === filters.platform) &&
      (!filters.roomId || run.room?.id === filters.roomId) &&
      run.failedRecently === true,
  );
}

export function recentFailureCount(
  history: readonly RunView[],
  filters: Pick<ListFilters, "platform" | "roomId">,
): number {
  return recentFailureRuns(history, filters).length;
}

export function pickSeedTab(
  center: TaskCenter,
  roomId: string,
  todos: readonly AutoMergeItem[] = [],
): TaskTab {
  const roomRuns = center.running.filter((run) => run.room?.id === roomId);
  if (roomRuns.some(isActiveRun)) return "running";
  if (roomRuns.some((run) => run.state === "queued")) return "queued";
  if (
    center.incidents.some((incident) => incident.roomId === roomId) ||
    todos.some((todo) => todo.roomId === roomId)
  ) {
    return "pending";
  }
  if (center.history.some((run) => run.room?.id === roomId)) return "history";
  return "running";
}

export function tabForRun(run: RunView, center: TaskCenter): TaskTab {
  if (center.running.some((item) => item.id === run.id)) {
    return run.state === "queued" ? "queued" : "running";
  }
  if (center.history.some((item) => item.id === run.id)) return "history";
  if (attentionRunsOf(center).some((item) => item.id === run.id)) {
    return run.failedRecently === true ? "history" : "pending";
  }
  if (isActiveRun(run)) return "running";
  if (run.state === "queued") return "queued";
  return "history";
}

/** 定位分页外关联场次时，近 24h 失败切到 recentFailed，其余待处理关联直接在待处理页定位。 */
export function revealRouteForRun(
  run: RunView,
  center: TaskCenter,
): { tab: TaskTab; result: HistoryResult } {
  const tab = tabForRun(run, center);
  if (tab === "history" && isAttentionOnlyRun(run, center)) {
    return { tab, result: "recentFailed" };
  }
  return { tab, result: "all" };
}

export function findRunInCenter(center: TaskCenter, runId: string): RunView | undefined {
  return allLocationRuns(center).find((run) => run.id === runId);
}

export type ActionKind = "stop" | "cancel" | "retry";

export type ActionRequest = {
  kind: ActionKind;
  runId: string;
  roomId?: string;
  taskId?: string;
  sessionId?: string;
  taskKind?: string;
  mode?: "queue" | "post";
  recordingSessionId?: string;
  recordingTaskId?: string;
  /** 多片段重试目标片段的本地化标识（由 clipText 生成）；单片段省略/为 null。 */
  clipLabel?: string | null;
  clipIndex?: number | null;
  clipCount?: number;
  host: string;
  title: string;
  platform: string;
  platformLabel: string;
  roomKey: string;
  kindLabel: string;
  actionLabel?: string;
  /** 明确存在“成品已保存但未加入媒体库”证据时，确认框说明会优先尝试补登记。 */
  publishedUnregistered?: boolean;
  lines: string[];
};

export function actionLockKey(request: ActionRequest): string {
  if (request.kind === "stop") return `stop:${request.runId}`;
  return `${request.kind}:${request.taskId ?? request.runId}`;
}

export type ScrollResetTarget = {
  scrollTo: (options: { top: number }) => void;
};

/**
 * 切页/筛选/排序时复位列表滚动：非 pending 页签的虚拟历史滚动在表体内层（body），
 * pending 页签的实际滚动容器已移到外层 panel-body；两处都复位，避免深滚后筛选仍停留在底部
 * 或从 pending 切到虚拟历史时外层残留偏移。轮询不会调用本函数。
 */
export function resetTaskListScroll(
  body: ScrollResetTarget | null | undefined,
  panelBody: ScrollResetTarget | null | undefined,
): void {
  panelBody?.scrollTo({ top: 0 });
  body?.scrollTo({ top: 0 });
}

export type TaskActionCopy = {
  title: string;
  description: string;
  confirmLabel: string;
  cancelLabel: string;
};

/** 重试确认框的目标上下文：仅在多片段目标带片段号时返回，单片段保持原有简单布局。 */
export function retryConfirmTarget(
  request: Pick<ActionRequest, "kind" | "clipLabel" | "kindLabel">,
): { clipLabel: string; kindLabel: string } | null {
  if (request.kind !== "retry") return null;
  const clipLabel = typeof request.clipLabel === "string" ? request.clipLabel.trim() : "";
  if (!clipLabel) return null;
  return { clipLabel, kindLabel: request.kindLabel };
}

/** 停录/取消/重试确认框共用文案；重试带目标片段时把片段号写入可见且可读屏的说明。 */
export function taskActionCopy(t: TFunction, request: ActionRequest): TaskActionCopy {
  if (request.kind === "stop") {
    return {
      title: t("tasks.confirmStopTitle"),
      description: t("tasks.confirmStopDesc"),
      confirmLabel: t("tasks.stopRecording"),
      cancelLabel: t("tasks.confirmContinueRecording"),
    };
  }
  if (request.kind === "cancel") {
    return {
      title: t("tasks.confirmCancelTitle", { kind: request.kindLabel }),
      description:
        request.mode === "queue"
          ? t("tasks.confirmCancelQueueDesc")
          : t("tasks.confirmCancelPostDesc", { kind: request.kindLabel }),
      confirmLabel:
        request.mode === "queue"
          ? t("tasks.confirmCancelQueueAction")
          : t("tasks.confirmCancelAction"),
      cancelLabel:
        request.mode === "queue"
          ? t("tasks.confirmKeepWaiting")
          : t("tasks.confirmKeepTask"),
    };
  }
  const target = retryConfirmTarget(request);
  const description = t(
    request.publishedUnregistered
      ? "tasks.confirmRetryPublishedDesc"
      : "tasks.confirmRetryDesc",
    {
      host: request.host,
      kind: request.kindLabel,
    },
  );
  return {
    title: t("tasks.confirmRetryTitle", { action: request.actionLabel ?? t("tasks.retry") }),
    description: target ? `${target.clipLabel} · ${description}` : description,
    confirmLabel: t("tasks.confirmRetryStart"),
    cancelLabel: t("tasks.confirmRetryLater"),
  };
}

export function recordingIdentity(recording: RecordingInfo): string {
  const taskId = typeof recording.taskId === "string" ? recording.taskId.trim() : "";
  return taskId || recording.sessionId || "";
}

export function validateActionRequest(
  request: ActionRequest,
  run: RunView | null | undefined,
  recording: RecordingInfo | null | undefined,
): boolean {
  if (!run || run.id !== request.runId) return false;
  if (request.kind === "stop") {
    if (run.state !== "recording" || !recording) return false;
    if (!request.roomId || recording.roomId !== request.roomId) return false;
    if (run.room?.id && run.room.id !== request.roomId) return false;
    if (!request.recordingSessionId || recording.sessionId !== request.recordingSessionId) {
      return false;
    }
    if (
      request.recordingTaskId &&
      recordingIdentity(recording) !== request.recordingTaskId
    ) {
      return false;
    }
    return true;
  }
  const task: TaskView | undefined = request.taskId
    ? run.tasks.find((item) => item.id === request.taskId)
    : undefined;
  if (!task || !request.sessionId || task.sessionId !== request.sessionId) return false;
  if (task.kind !== request.taskKind) return false;
  if (request.kind === "cancel") {
    const mode = cancelModeOf(task);
    if (!mode) return false;
    if (request.mode && request.mode !== mode) return false;
    return true;
  }
  // 旧会话的延迟分段会在确认期间顺延片号，任务和会话 ID 此时都可能不变。
  if (request.clipIndex !== undefined && request.clipIndex !== task.clipIndex) return false;
  if (request.clipCount !== undefined && request.clipCount !== task.clipCount) return false;
  return retryableTaskAllowed(run, task);
}

/**
 * 重试请求成功后，清除会遮住该任务的条件；保留仍与任务匹配的平台/房间筛选。
 * 返回新的筛选和默认页签；调用方拿到新快照后再按实际状态落位。
 */
export function retryRevealState(
  filters: ListFilters,
  run: Pick<RunView, "room"> | null | undefined,
): { tab: TaskTab; filters: ListFilters } {
  let platform = filters.platform;
  let roomId = filters.roomId;
  if (run) {
    if (platform && run.room?.platform !== platform) platform = null;
    if (roomId && run.room?.id !== roomId) roomId = null;
  } else {
    platform = null;
    roomId = null;
  }
  return {
    tab: "running",
    filters: {
      query: "",
      platform,
      roomId,
      kind: "all",
      result: "all",
      recordingsOnly: false,
    },
  };
}

/**
 * 把历史虚拟列表滚动到选中/定位行：已经完整可见时不移动，否则居中到视口并限制在可滚动范围内。
 * 返回 null 表示无需滚动（或参数无效）。
 */
export function historyRevealScrollTop(input: {
  index: number;
  rowHeight: number;
  scrollTop: number;
  viewportHeight: number;
  totalRows: number;
}): number | null {
  const { index, rowHeight, scrollTop, viewportHeight, totalRows } = input;
  if (!Number.isInteger(index) || index < 0 || index >= totalRows) return null;
  if (!(rowHeight > 0) || !(viewportHeight > 0)) return null;
  const rowTop = index * rowHeight;
  const rowBottom = rowTop + rowHeight;
  const visibleTop = Math.max(0, scrollTop);
  const visibleBottom = visibleTop + viewportHeight;
  if (rowTop >= visibleTop && rowBottom <= visibleBottom) return null;
  const max = Math.max(0, totalRows * rowHeight - viewportHeight);
  const centered = rowTop - (viewportHeight - rowHeight) / 2;
  return Math.max(0, Math.min(max, Math.round(centered)));
}

/**
 * 一次定位只滚动一次：相同选中的重复渲染（轮询、用户滚动）不再滚动；
 * 选中清空后复位，下次重新选中同一行仍可再次定位。
 */
export function createHistoryRevealGate(): { consume: (selectedId: string | null) => boolean } {
  let last: string | null = null;
  return {
    consume(selectedId) {
      if (!selectedId) {
        last = null;
        return false;
      }
      if (last === selectedId) return false;
      last = selectedId;
      return true;
    },
  };
}

/**
 * 把跨 Run 事件命中映射到当前已加载的 Run：必须由 sessionId / clip / task / runId
 * 建立真实归属，不能仅凭平台或房间号猜测，避免定位到同房间的另一场录制。
 */
export function findRunForHit(
  hit: Pick<
    TaskEventHit,
    "runId" | "taskId" | "sessionId" | "groupId" | "roomId" | "platform" | "roomKey"
  >,
  runs: readonly RunView[],
): RunView | null {
  if (hit.sessionId) {
    const bySession = runs.find(
      (run) =>
        run.clips.some((clip) => clip.sessionId === hit.sessionId) ||
        run.tasks.some((task) => task.sessionId === hit.sessionId),
    );
    if (bySession) return bySession;
  }
  if (hit.runId) {
    const exact = runs.find((run) => run.id === hit.runId);
    if (exact) return exact;
    if (hit.runId.startsWith("session:")) {
      const sessionId = hit.runId.slice("session:".length);
      const byAlias = runs.find(
        (run) =>
          run.id === `session:${sessionId}` ||
          run.tasks.some((task) => task.sessionId === sessionId) ||
          run.clips.some((clip) => clip.sessionId === sessionId),
      );
      if (byAlias) return byAlias;
    }
  }
  if (hit.groupId) {
    const byGroup = runs.find((run) => run.id === `session:${hit.groupId}`);
    if (byGroup) return byGroup;
  }
  if (hit.taskId) {
    const byTask = runs.find((run) => run.tasks.some((task) => task.id === hit.taskId));
    if (byTask) return byTask;
  }
  return null;
}
