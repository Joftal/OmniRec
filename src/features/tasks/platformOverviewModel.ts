import type { PlatformHealth } from "../../lib/bindings/PlatformHealth";
import type { PlatformRoomState as IpcRoomState } from "../../lib/bindings/PlatformRoomState";
import type { RoomRecord } from "../../lib/bindings/RoomRecord";
import type { RoomView } from "../../lib/bindings/RoomView";
import type { RunView } from "../../lib/bindings/RunView";
import type { TaskCenter } from "../../lib/bindings/TaskCenter";
import { recordingWaitKind } from "../recording/recordingWaitKind.ts";
import { recordingForRun } from "./runStatus.ts";

export type Tone = "ok" | "warn" | "bad" | "muted" | "accent";
export type LoginState = "ok" | "suspended" | "expired" | "none" | "unknown";
export type MonitorOutcome =
  | "ok"
  | "throttled"
  | "failed"
  | "retry"
  | "paused"
  | "unknown"
  | "stale";
export type MonitorState =
  | "disabled"
  | "no-rooms"
  | "all-paused"
  | "checking"
  | "backoff"
  | "unknown"
  | "not-checked"
  | "first-pending"
  | "polling"
  | "outcome-throttled"
  | "outcome-failed"
  | "outcome-retry"
  | "outcome-paused"
  | "outcome-unknown"
  | "outcome-stale";
export type RecordingCategory =
  | "normal"
  | "downgraded"
  | "reconnecting"
  | "repair"
  | "roomOffline"
  | "roomPaused"
  | "roomUnconfirmed"
  | "unknown";

/** 统一 IPC 契约 PlatformRoomState 的前端窄化结果：未知枚举收敛为 unknown。 */
export type PlatformRoomLiveState = "live" | "offline" | "unknown";
export type PlatformRoomUnknownReason =
  | "paused"
  | "disabled"
  | "unavailable"
  | "pending"
  | "stale"
  | "throttled"
  | "failed"
  | "retry"
  | "network"
  | "unknown";
export type PlatformRoomRoute = "batch" | "single" | "fallback" | "snapshot" | "unknown";
export type RoomStateView = {
  soopMonitor?: IpcRoomState["soopMonitor"];
  roomId: string;
  liveState: PlatformRoomLiveState;
  reason: PlatformRoomUnknownReason | null;
  route: PlatformRoomRoute;
  recording: boolean;
  checking: boolean;
  backoff: boolean;
};

export const ROOM_UNKNOWN_REASONS: readonly PlatformRoomUnknownReason[] = [
  "failed",
  "throttled",
  "retry",
  "network",
  "stale",
  "disabled",
  "unavailable",
  "pending",
  "unknown",
  "paused",
];
export const ROOM_PENDING_REASONS: readonly PlatformRoomUnknownReason[] = ROOM_UNKNOWN_REASONS.filter(
  (reason) => reason !== "paused",
);
export const ROOM_ROUTES: readonly PlatformRoomRoute[] = [
  "batch",
  "single",
  "fallback",
  "snapshot",
  "unknown",
];
export const ROOM_LIST_PAGE = 8;
export const RELATED_LIST_PAGE = 5;

export const ROOM_REASON_KEYS: Record<PlatformRoomUnknownReason, string> = {
  paused: "taskPlatforms.roomReasonPaused",
  disabled: "taskPlatforms.roomReasonDisabled",
  unavailable: "taskPlatforms.roomReasonUnavailable",
  pending: "taskPlatforms.roomReasonPending",
  stale: "taskPlatforms.roomReasonStale",
  throttled: "taskPlatforms.roomReasonThrottled",
  failed: "taskPlatforms.roomReasonFailed",
  retry: "taskPlatforms.roomReasonRetry",
  network: "taskPlatforms.roomReasonNetwork",
  unknown: "taskPlatforms.roomReasonUnknown",
};

export const ROOM_ROUTE_KEYS: Record<PlatformRoomRoute, string> = {
  batch: "taskPlatforms.routeBatch",
  single: "taskPlatforms.routeSingle",
  fallback: "taskPlatforms.routeFallback",
  snapshot: "taskPlatforms.routeSnapshot",
  unknown: "taskPlatforms.routeUnknown",
};

export const TONE_TEXT: Record<Tone, string> = {
  ok: "text-live",
  warn: "text-warn",
  bad: "text-rec",
  muted: "text-muted",
  accent: "text-accent-text",
};

/** 短键（如 noticeOutcomeTitle）统一补 taskPlatforms 前缀；已是完整键时保持原样。 */
export function taskPlatformsKey(key: string): string {
  const trimmed = String(key ?? "").trim();
  if (!trimmed) return "taskPlatforms.";
  return trimmed.startsWith("taskPlatforms.") ? trimmed : `taskPlatforms.${trimmed}`;
}

export const LOGIN_TEXT: Record<LoginState, { key: string; tone: Tone }> = {
  ok: { key: "taskPlatforms.loginOk", tone: "ok" },
  suspended: { key: "taskPlatforms.loginSuspended", tone: "warn" },
  expired: { key: "taskPlatforms.loginExpired", tone: "bad" },
  none: { key: "taskPlatforms.loginNone", tone: "muted" },
  unknown: { key: "taskPlatforms.loginUnknown", tone: "warn" },
};

export const MONITOR_OUTCOME_TEXT: Record<MonitorOutcome, { key: string; tone: Tone }> = {
  ok: { key: "taskPlatforms.outcomeOk", tone: "ok" },
  throttled: { key: "taskPlatforms.outcomeThrottled", tone: "warn" },
  failed: { key: "taskPlatforms.outcomeFailed", tone: "bad" },
  retry: { key: "taskPlatforms.outcomeRetry", tone: "warn" },
  paused: { key: "taskPlatforms.outcomePaused", tone: "warn" },
  unknown: { key: "taskPlatforms.outcomeUnknown", tone: "warn" },
  stale: { key: "taskPlatforms.outcomeStale", tone: "warn" },
};

export const MONITOR_TEXT: Record<MonitorState, { key: string; tone: Tone }> = {
  polling: { key: "taskPlatforms.monitorPolling", tone: "ok" },
  checking: { key: "taskPlatforms.monitorChecking", tone: "accent" },
  backoff: { key: "taskPlatforms.monitorBackoff", tone: "warn" },
  disabled: { key: "taskPlatforms.monitorDisabled", tone: "muted" },
  "no-rooms": { key: "taskPlatforms.monitorNoRooms", tone: "muted" },
  "all-paused": { key: "taskPlatforms.monitorAllPaused", tone: "muted" },
  "first-pending": { key: "taskPlatforms.monitorFirstPending", tone: "muted" },
  "not-checked": { key: "taskPlatforms.monitorNotChecked", tone: "muted" },
  unknown: { key: "taskPlatforms.monitorUnknown", tone: "muted" },
  "outcome-throttled": MONITOR_OUTCOME_TEXT.throttled,
  "outcome-failed": MONITOR_OUTCOME_TEXT.failed,
  "outcome-retry": MONITOR_OUTCOME_TEXT.retry,
  "outcome-paused": MONITOR_OUTCOME_TEXT.paused,
  "outcome-unknown": MONITOR_OUTCOME_TEXT.unknown,
  "outcome-stale": MONITOR_OUTCOME_TEXT.stale,
};

const OUTCOME_VALUES = new Set<string>([
  "ok",
  "throttled",
  "failed",
  "retry",
  "paused",
  "unknown",
  "stale",
]);
const ROOM_REASON_VALUES = new Set<string>(ROOM_UNKNOWN_REASONS);
const ROOM_ROUTE_VALUES = new Set<string>(ROOM_ROUTES);

const finiteNumber = (value: unknown): number | null =>
  typeof value === "number" && Number.isFinite(value) ? value : null;

export function nonNegativeCount(value: unknown): number {
  const number = finiteNumber(value);
  return number == null ? 0 : Math.max(0, Math.trunc(number));
}

/** 未提供字段（旧绑定）返回 undefined；显式 null 表示无结果。 */
export function monitorOutcomeOf(health: PlatformHealth): MonitorOutcome | null {
  const raw: unknown = health.monitorOutcome;
  if (raw == null) return null;
  if (typeof raw !== "string") return "unknown";
  const value = raw.trim().toLowerCase();
  return OUTCOME_VALUES.has(value) ? (value as MonitorOutcome) : "unknown";
}

export type RoomHealthInput = {
  rooms?: number;
  live?: number;
  paused?: number;
  unconfirmedRoomIds?: readonly unknown[] | null;
  roomStates?: readonly IpcRoomState[] | null;
  /** 设置不可读为 null、关闭为 false：都不能继续沿用旧检查路径。 */
  monitorEnabled?: boolean | null;
};

/** 未确认当前直播状态的房间 ID（去重并保持稳定顺序）。 */
export function unconfirmedRoomIds(health: RoomHealthInput): string[] {
  const raw = health.unconfirmedRoomIds;
  if (!Array.isArray(raw)) return [];
  const seen = new Set<string>();
  const ids: string[] = [];
  for (const item of raw) {
    if (typeof item !== "string") continue;
    const id = item.trim();
    if (!id || seen.has(id)) continue;
    seen.add(id);
    ids.push(id);
  }
  return ids;
}

const ROOM_STATES_CACHE = new WeakMap<RoomHealthInput, RoomStateView[] | null>();

/**
 * 解析逐房快照。字段缺失、非数组或旧绑定/模拟未提供时返回 null（走旧字段降级）；
 * 未知枚举一律收敛为 unknown，不编造 live/offline 原因或检查路径。
 * 同一只读平台快照对象的结果按 WeakMap 缓存，渲染多次复用同一数组。
 */
export function normalizeRoomStates(health: RoomHealthInput): RoomStateView[] | null {
  if (ROOM_STATES_CACHE.has(health)) return ROOM_STATES_CACHE.get(health) ?? null;
  const raw = health.roomStates;
  let parsed: RoomStateView[] | null = null;
  if (Array.isArray(raw)) {
    const seen = new Set<string>();
    const states: RoomStateView[] = [];
    for (const item of raw) {
      if (!item || typeof item !== "object") continue;
      const roomId = typeof item.roomId === "string" ? item.roomId.trim() : "";
      if (!roomId || seen.has(roomId)) continue;
      seen.add(roomId);
      const liveRaw =
        typeof item.liveState === "string" ? item.liveState.trim().toLowerCase() : "";
      const liveState: PlatformRoomLiveState =
        liveRaw === "live" || liveRaw === "offline" ? liveRaw : "unknown";
      let reason: PlatformRoomUnknownReason | null = null;
      if (liveState === "unknown") {
        const reasonRaw = typeof item.reason === "string" ? item.reason.trim().toLowerCase() : "";
        reason =
          reasonRaw && ROOM_REASON_VALUES.has(reasonRaw)
            ? (reasonRaw as PlatformRoomUnknownReason)
            : "unknown";
      }
      const routeRaw =
        typeof item.route === "string" ? item.route.trim().toLowerCase() : "";
      const staleMonitorEnabled =
        health.monitorEnabled === false || health.monitorEnabled === null;
      const route: PlatformRoomRoute =
        !staleMonitorEnabled && routeRaw && ROOM_ROUTE_VALUES.has(routeRaw)
          ? (routeRaw as PlatformRoomRoute)
          : "unknown";
      states.push({
        ...(!staleMonitorEnabled && item.soopMonitor?.roomId === roomId ? { soopMonitor: item.soopMonitor } : {}),
        roomId,
        liveState,
        reason,
        route,
        recording: item.recording === true,
        checking: !staleMonitorEnabled && item.checking === true,
        backoff: !staleMonitorEnabled && item.backoff === true,
      });
    }
    // 平台还有房间但逐房列表为空（旧模拟/缺字段）时按缺失处理，退回旧字段。
    parsed = states.length === 0 && nonNegativeCount(health.rooms) > 0 ? null : states;
  }
  ROOM_STATES_CACHE.set(health, parsed);
  return parsed;
}

export type RoomCounts = {
  total: number;
  live: number;
  offline: number;
  unknown: number;
  paused: number;
  source: "states" | "legacy";
};

function computeRoomCounts(
  health: RoomHealthInput,
  states: RoomStateView[] | null,
): RoomCounts {
  const rooms = nonNegativeCount(health.rooms);
  if (states) {
    let live = 0;
    let offline = 0;
    let unknown = 0;
    let paused = 0;
    for (const state of states) {
      if (state.liveState === "live") live += 1;
      else if (state.liveState === "offline") offline += 1;
      else if (state.reason === "paused") paused += 1;
      else unknown += 1;
    }
    const total = Math.max(rooms, states.length);
    unknown += Math.max(0, total - states.length);
    return { total, live, offline, unknown, paused, source: "states" };
  }
  const total = rooms;
  const live = Math.min(nonNegativeCount(health.live), total);
  const paused = Math.min(nonNegativeCount(health.paused), total - live);
  if (Array.isArray(health.unconfirmedRoomIds)) {
    const unconfirmed = Math.min(unconfirmedRoomIds(health).length, total - live);
    const unknown = Math.max(0, unconfirmed - paused);
    const offline = Math.max(0, total - live - paused - unknown);
    return { total, live, offline, unknown, paused, source: "legacy" };
  }
  const unknown = Math.max(0, total - live - paused);
  return { total, live, offline: 0, unknown, paused, source: "legacy" };
}

export type RoomReasonSummary = {
  available: boolean;
  counts: Record<PlatformRoomUnknownReason, number>;
};

function emptyReasonCounts(): Record<PlatformRoomUnknownReason, number> {
  const counts = {} as Record<PlatformRoomUnknownReason, number>;
  for (const reason of ROOM_UNKNOWN_REASONS) counts[reason] = 0;
  return counts;
}

function computeRoomReasons(
  states: RoomStateView[] | null,
  countsRoom: RoomCounts,
): RoomReasonSummary {
  const counts = emptyReasonCounts();
  if (states) {
    for (const state of states) {
      if (state.liveState !== "unknown") continue;
      counts[state.reason ?? "unknown"] += 1;
    }
    counts.unknown += Math.max(0, countsRoom.total - states.length);
    return { available: true, counts };
  }
  counts.paused = countsRoom.paused;
  counts.unknown = countsRoom.unknown;
  return { available: false, counts };
}

export type RoomSnapshot = {
  states: RoomStateView[] | null;
  counts: RoomCounts;
  reasons: RoomReasonSummary;
};

const ROOM_SNAPSHOT_CACHE = new WeakMap<RoomHealthInput, RoomSnapshot>();

/** 每个只读平台快照只解析一次房态、互斥计数与原因分布，供表格/抽屉/KPI 共用。 */
export function roomSnapshot(health: RoomHealthInput): RoomSnapshot {
  const cached = ROOM_SNAPSHOT_CACHE.get(health);
  if (cached) return cached;
  const states = normalizeRoomStates(health);
  const counts = computeRoomCounts(health, states);
  const reasons = computeRoomReasons(states, counts);
  const snapshot = { states, counts, reasons };
  ROOM_SNAPSHOT_CACHE.set(health, snapshot);
  return snapshot;
}

/**
 * 四个互斥房态：live（确认在播）、offline（确认未播）、unknown（待确认，不含暂停）、
 * paused（暂停监控），恒有 total = live + offline + unknown + paused。
 * 旧绑定缺少 roomStates 时从 live/paused/unconfirmedRoomIds 降级推导；
 * 缺少 unconfirmedRoomIds 时无法确认的房间全部归入 unknown，不虚构 offline。
 */
export function roomCounts(health: RoomHealthInput): RoomCounts {
  return roomSnapshot(health).counts;
}

/** 逐原因计数（包含 paused 与待确认原因）；旧字段缺少原因时统一归入 unknown。 */
export function roomReasonSummary(health: RoomHealthInput): RoomReasonSummary {
  return roomSnapshot(health).reasons;
}

export function roomReasonEntries(
  summary: RoomReasonSummary,
  options: { includePaused?: boolean } = {},
): Array<{ reason: PlatformRoomUnknownReason; count: number }> {
  const includePaused = options.includePaused === true;
  const order = includePaused ? ROOM_UNKNOWN_REASONS : ROOM_PENDING_REASONS;
  return order
    .map((reason) => ({ reason, count: summary.counts[reason] ?? 0 }))
    .filter((entry) => entry.count > 0);
}

export type PendingReasonDigest = {
  entries: Array<{ reason: PlatformRoomUnknownReason; count: number }>;
  /** 全部待确认房间共享同一原因时返回该原因，供抽屉压缩重复说明。 */
  singleReason: PlatformRoomUnknownReason | null;
};

/** 待确认原因摘要；只有逐房原因可用、仅一种原因且覆盖全部待确认房间时才算单一原因。 */
export function pendingReasonDigest(
  summary: RoomReasonSummary,
  unknownCount: number,
): PendingReasonDigest {
  const entries = roomReasonEntries(summary);
  const unknown = nonNegativeCount(unknownCount);
  const singleReason =
    summary.available && unknown > 0 && entries.length === 1 && entries[0].count === unknown
      ? entries[0].reason
      : null;
  return { entries, singleReason };
}

export function roomReasonLabel(
  reason: PlatformRoomUnknownReason,
  translate: (key: string) => string,
): string {
  return translate(ROOM_REASON_KEYS[reason]);
}

/** 例：「检查失败 1 · 限流 2」；完整文本由调用方放进 title/Tooltip。 */
export function roomReasonSummaryText(
  summary: RoomReasonSummary,
  translate: (key: string) => string,
  options: { includePaused?: boolean } = {},
): string {
  return roomReasonEntries(summary, options)
    .map((entry) => `${roomReasonLabel(entry.reason, translate)} ${entry.count}`)
    .join(" · ");
}

export function routeLabel(
  route: PlatformRoomRoute,
  translate: (key: string) => string,
): string {
  return translate(ROOM_ROUTE_KEYS[route]);
}

export type RouteMix = {
  available: boolean;
  counts: Record<PlatformRoomRoute, number>;
  total: number;
};

/** 最近一次有效派发的实际检查路径分布；无 states 时不可用，绝不把 batchRooms 配置数当检查数。 */
export function routeMix(
  states: readonly RoomStateView[] | null | undefined,
  roomTotal = 0,
): RouteMix {
  const counts: Record<PlatformRoomRoute, number> = {
    batch: 0,
    single: 0,
    fallback: 0,
    snapshot: 0,
    unknown: 0,
  };
  if (states == null) return { available: false, counts, total: 0 };
  for (const state of states) {
    const route = ROOM_ROUTE_VALUES.has(state.route) ? state.route : "unknown";
    counts[route] += 1;
  }
  const total = Math.max(nonNegativeCount(roomTotal), states.length);
  counts.unknown += Math.max(0, total - states.length);
  return { available: true, counts, total };
}

export function loginState(health: PlatformHealth): LoginState {
  if (health.auth === "ok") return "ok";
  if (health.auth === "suspended") return "suspended";
  if (health.auth === "expired") return "expired";
  if (health.auth === "none") return "none";
  return "unknown";
}

export function isOutcomeProblemMonitor(monitor: MonitorState): boolean {
  return monitor.startsWith("outcome-");
}

export function isAdverseMonitor(monitor: MonitorState): boolean {
  return monitor === "backoff" || isOutcomeProblemMonitor(monitor);
}

const NO_ACTIVE_CHECK_STATES: ReadonlySet<MonitorState> = new Set<MonitorState>([
  "disabled",
  "no-rooms",
  "all-paused",
  "unknown",
  "not-checked",
  "first-pending",
]);

/**
 * 当前是否存在活跃监控/检查；false 时 24h 指标只是本次运行历史统计，不代表当前状态。
 * outcome-stale 在全局快照新鲜时只代表部分房间结果过期（其他房间仍会继续检查），
 * 只有全局 stale 才算当前无活跃检查可依据。
 */
export function monitorHasActiveChecks(monitor: MonitorState, stale = false): boolean {
  if (stale) return false;
  if (monitor === "outcome-stale") return true;
  return !NO_ACTIVE_CHECK_STATES.has(monitor);
}

/**
 * 登录、监控、录制独立。monitorOutcome 的异常值优先于正常/检查中；
 * 全局快照过期（stale）或 createdAt 过期时不显示为正常。
 */
export function monitorState(
  health: PlatformHealth,
  options: { stale?: boolean } = {},
): MonitorState {
  if (options.stale) return "outcome-stale";
  if (health.monitorEnabled === false) return "disabled";
  const rooms = nonNegativeCount(health.rooms);
  const paused = nonNegativeCount(health.paused);
  if (rooms <= 0) return "no-rooms";
  if (paused >= rooms) return "all-paused";
  const outcome = monitorOutcomeOf(health);
  if (outcome === "throttled") return "outcome-throttled";
  if (outcome === "failed") return "outcome-failed";
  if (outcome === "retry") return "outcome-retry";
  if (outcome === "paused") return "outcome-paused";
  if (outcome === "stale") return "outcome-stale";
  if (outcome === "unknown") return "outcome-unknown";
  if (health.checking) return "checking";
  if (health.backoff) return "backoff";
  if (health.monitorEnabled == null) return "unknown";
  if (outcome === "ok") return "polling";
  return health.nextCheckInSecs != null ? "first-pending" : "not-checked";
}

export type CheckMetrics = {
  count: number;
  ok: number;
  alerts: number;
  throttled: number;
  failed: number;
  retry: number;
  unknown: number;
  latencyMs: number | null;
  rate: number | null;
  since: number | null;
};

/** 只使用后端返回的真实统计；无样本时成功率与耗时为 null，显示 —。 */
export function checkMetrics(health: PlatformHealth): CheckMetrics {
  const count = nonNegativeCount(health.checkCount24h);
  const ok = Math.min(count, nonNegativeCount(health.checkOk24h));
  const alerts = Math.min(count, nonNegativeCount(health.checkAlerts24h));
  const latencyRaw = finiteNumber(health.checkLatencyMs);
  const latencyMs =
    count > 0 && latencyRaw != null && latencyRaw >= 0 ? latencyRaw : null;
  const rawSince = finiteNumber(health.metricsSince);
  const since = rawSince != null && rawSince > 0 ? Math.trunc(rawSince) : null;
  return {
    count,
    ok,
    alerts,
    throttled: nonNegativeCount(health.checkThrottled24h),
    failed: nonNegativeCount(health.checkFailed24h),
    retry: nonNegativeCount(health.checkRetry24h),
    unknown: nonNegativeCount(health.checkUnknown24h),
    latencyMs,
    rate: count > 0 ? (ok / count) * 100 : null,
    since,
  };
}

export type LiveInfo = {
  confirmedLive: number;
  totalRooms: number;
  unconfirmedIds: string[];
  unconfirmed: number;
};

/** live 仅计确认在播；unconfirmed 仅计待确认（不含暂停）。 */
export function liveInfo(health: RoomHealthInput): LiveInfo {
  const { states, counts } = roomSnapshot(health);
  const unconfirmedIds = states
    ? states
        .filter((state) => state.liveState === "unknown" && state.reason !== "paused")
        .map((state) => state.roomId)
    : unconfirmedRoomIds(health);
  return {
    confirmedLive: counts.live,
    totalRooms: counts.total,
    unconfirmedIds,
    unconfirmed: counts.unknown,
  };
}

export type RecordingHint = {
  total: number;
  normal: number;
  downgraded: number;
  reconnecting: number;
  repair: number;
  roomOffline: number;
  roomPaused: number;
  roomUnconfirmed: number;
  unknown: number;
  abnormal: number;
  issueCount: number;
  unavailable: boolean;
  tone: "ok" | "warn" | "none";
};

function emptyRecordingHint(total = 0): RecordingHint {
  return {
    total,
    normal: 0,
    downgraded: 0,
    reconnecting: 0,
    repair: 0,
    roomOffline: 0,
    roomPaused: 0,
    roomUnconfirmed: 0,
    unknown: total,
    abnormal: 0,
    issueCount: total,
    unavailable: false,
    tone: total > 0 ? "warn" : "none",
  };
}

export type RecordingHintHealth = Pick<PlatformHealth, "recording"> &
  Partial<PlatformHealth>;

export type RecordingHintOptions = {
  viewsUnavailable?: boolean;
  stale?: boolean;
  roomStates?: RoomStateView[] | null;
};

/**
 * 录制提示由真实活动会话派生：
 * - 总数始终采用后端活动录制房间数；
 * - 有逐房快照时只认 state.recording === true 的房间，避免并行快照错配让他房占用录制名额；
 * - 仅合并同一运行/房间/录制会话，重复出现的同会话只计一次；
 * - 等待修复 / 重连 / 降档优先保留；
 * - 正常仅在房态确认在播且快照确认该房在录时成立；
 * - 明确未播、暂停、待确认/过期/无最新结果分别归类，不互相冒充；
 * - 启动、收尾、后处理不增加录制数；
 * - views 不可用或后端计数多于可核对会话时记为未确认，不宣称正常。
 */
export function recordingHint(
  platform: string,
  health: RecordingHintHealth,
  running: readonly RunView[],
  views: Record<string, RoomView>,
  options: RecordingHintOptions = {},
): RecordingHint {
  const total = nonNegativeCount(health.recording);
  if (total <= 0) return emptyRecordingHint(0);
  if (options.viewsUnavailable) {
    return {
      ...emptyRecordingHint(total),
      abnormal: 0,
      unknown: total,
      issueCount: total,
      unavailable: true,
      tone: "warn",
    };
  }
  const states =
    options.roomStates !== undefined ? options.roomStates : roomSnapshot(health).states;
  const stateById = new Map((states ?? []).map((state) => [state.roomId, state] as const));
  const rawUnconfirmed = health.unconfirmedRoomIds;
  const hasLegacyUnconfirmed = Array.isArray(rawUnconfirmed);
  const legacyUnconfirmed = new Set(
    hasLegacyUnconfirmed ? unconfirmedRoomIds(health) : [],
  );
  const classify = (roomId: string, view: RoomView | undefined): RecordingCategory => {
    if (options.stale) return "roomUnconfirmed";
    if (states) {
      const state = stateById.get(roomId);
      if (!state) return "roomUnconfirmed";
      if (state.liveState === "live") return "normal";
      if (state.liveState === "offline") return "roomOffline";
      if (state.reason === "paused") return "roomPaused";
      return "roomUnconfirmed";
    }
    if (!view?.room) return "roomUnconfirmed";
    if (view.room.monitorPaused) return "roomPaused";
    if (!hasLegacyUnconfirmed || legacyUnconfirmed.has(roomId)) return "roomUnconfirmed";
    return view.room.isLive === true ? "normal" : "roomOffline";
  };
  const counts: Record<RecordingCategory, number> = {
    normal: 0,
    downgraded: 0,
    reconnecting: 0,
    repair: 0,
    roomOffline: 0,
    roomPaused: 0,
    roomUnconfirmed: 0,
    unknown: 0,
  };
  const seen = new Set<string>();
  let matched = 0;
  for (const run of running) {
    if (matched >= total) break;
    if (!run.room || run.room.platform !== platform) continue;
    if (run.state !== "recording" || run.stage === "starting" || run.stage === "finalizing") {
      continue;
    }
    // 逐房快照可用时按 roomId 精确核对录制归属；recording !== true 的运行不占录制名额。
    if (states) {
      const state = stateById.get(run.room.id);
      if (!state || state.recording !== true) continue;
    }
    const view = views[run.room.id];
    const recording = recordingForRun(run, views);
    if (!recording) continue;
    if (recording.phase === "starting" || recording.phase === "finalizing") continue;
    const sessionId = String(recording.sessionId ?? "").trim();
    const key = `${run.room.id}\u0000${sessionId || run.id}`;
    if (seen.has(key)) continue;
    seen.add(key);

    let category: RecordingCategory = "normal";
    const repairReason =
      recording.phase === "waiting_repair" ||
      recording.waitingReason === "repair" ||
      recording.waitingReason === "proxy_config" ||
      recording.waitingReason === "proxy_restricted";
    const wait = recordingWaitKind(recording);
    if (repairReason || wait === "repair") {
      category = "repair";
    } else if (
      wait === "network" ||
      recording.phase === "waiting_network" ||
      recording.phase === "reconnecting" ||
      recording.phase === "waiting"
    ) {
      category = "reconnecting";
    } else if (recording.qualityState === "lower" || recording.qualityState === "deferred") {
      category = "downgraded";
    } else {
      category = classify(run.room.id, view);
    }
    counts[category] += 1;
    matched += 1;
  }
  counts.unknown = Math.max(0, total - matched);
  const abnormal = counts.downgraded + counts.reconnecting + counts.repair;
  const issueCount =
    abnormal + counts.roomOffline + counts.roomPaused + counts.roomUnconfirmed + counts.unknown;
  return {
    total,
    normal: counts.normal,
    downgraded: counts.downgraded,
    reconnecting: counts.reconnecting,
    repair: counts.repair,
    roomOffline: counts.roomOffline,
    roomPaused: counts.roomPaused,
    roomUnconfirmed: counts.roomUnconfirmed,
    unknown: counts.unknown,
    abnormal,
    issueCount,
    unavailable: false,
    tone: issueCount > 0 ? "warn" : "ok",
  };
}

export type RecordingText = { key: string; count: number | null };

/** 录制提示短文案的键与计数；未播/暂停/待确认/缺快照与未确认不会用「正常」覆盖。 */
export function recordingShortText(hint: RecordingHint): RecordingText {
  if (hint.total <= 0) return { key: "taskPlatforms.recNone", count: null };
  if (hint.unavailable) {
    return { key: "taskPlatforms.recUnavailable", count: hint.total };
  }
  if (hint.issueCount <= 0) return { key: "taskPlatforms.recNormal", count: hint.normal };
  const categories: RecordingText[] = [];
  if (hint.downgraded > 0) {
    categories.push({ key: "taskPlatforms.recDowngraded", count: hint.downgraded });
  }
  if (hint.reconnecting > 0) {
    categories.push({ key: "taskPlatforms.recReconnecting", count: hint.reconnecting });
  }
  if (hint.repair > 0) {
    categories.push({ key: "taskPlatforms.recRepair", count: hint.repair });
  }
  if (hint.roomOffline > 0) {
    categories.push({ key: "taskPlatforms.recRoomOffline", count: hint.roomOffline });
  }
  if (hint.roomPaused > 0) {
    categories.push({ key: "taskPlatforms.recRoomPaused", count: hint.roomPaused });
  }
  if (hint.roomUnconfirmed > 0) {
    categories.push({ key: "taskPlatforms.recRoomUnconfirmed", count: hint.roomUnconfirmed });
  }
  if (hint.unknown > 0) {
    categories.push({ key: "taskPlatforms.recUnknown", count: hint.unknown });
  }
  if (categories.length === 1) return categories[0];
  return { key: "taskPlatforms.recAttention", count: hint.issueCount };
}

export function recordingParts(hint: RecordingHint): RecordingText[] {
  if (hint.total <= 0) return [];
  if (hint.unavailable) {
    return [{ key: "taskPlatforms.recUnavailable", count: hint.total }];
  }
  const parts: RecordingText[] = [];
  if (hint.downgraded > 0) {
    parts.push({ key: "taskPlatforms.recDowngraded", count: hint.downgraded });
  }
  if (hint.reconnecting > 0) {
    parts.push({ key: "taskPlatforms.recReconnecting", count: hint.reconnecting });
  }
  if (hint.repair > 0) {
    parts.push({ key: "taskPlatforms.recRepair", count: hint.repair });
  }
  if (hint.roomOffline > 0) {
    parts.push({ key: "taskPlatforms.recRoomOffline", count: hint.roomOffline });
  }
  if (hint.roomPaused > 0) {
    parts.push({ key: "taskPlatforms.recRoomPaused", count: hint.roomPaused });
  }
  if (hint.roomUnconfirmed > 0) {
    parts.push({ key: "taskPlatforms.recRoomUnconfirmed", count: hint.roomUnconfirmed });
  }
  if (hint.normal > 0) {
    parts.push({ key: "taskPlatforms.recNormal", count: hint.normal });
  }
  if (hint.unknown > 0) {
    parts.push({ key: "taskPlatforms.recUnknown", count: hint.unknown });
  }
  return parts;
}

const OUTCOME_ENTRY_SHORT: Partial<Record<MonitorState, { key: string; tone: Tone }>> = {
  "outcome-throttled": { key: "taskPlatforms.shortOutcomeThrottled", tone: "warn" },
  "outcome-failed": { key: "taskPlatforms.shortOutcomeFailed", tone: "bad" },
  "outcome-retry": { key: "taskPlatforms.shortOutcomeRetry", tone: "warn" },
  "outcome-paused": { key: "taskPlatforms.shortOutcomePaused", tone: "warn" },
  "outcome-unknown": { key: "taskPlatforms.shortOutcomeUnknown", tone: "warn" },
  "outcome-stale": { key: "taskPlatforms.shortOutcomeStale", tone: "warn" },
};

export type IssueInfo = {
  key: string;
  tone: Tone;
  count?: number | null;
};

/** 详情「异常 / 说明」在缺少后端 message 时的真实状态摘要，不写成“无异常”。 */
export function platformIssueInfo(
  login: LoginState,
  monitor: MonitorState,
  recording: RecordingHint,
): IssueInfo {
  if (login === "suspended") return LOGIN_TEXT.suspended;
  if (login === "expired") return { key: "taskPlatforms.shortAuthExpired", tone: "bad" };
  if (login === "unknown") return { key: "taskPlatforms.shortAuthUnknown", tone: "warn" };
  const outcomeShort = OUTCOME_ENTRY_SHORT[monitor];
  if (outcomeShort) return { key: outcomeShort.key, tone: outcomeShort.tone };
  if (monitor === "backoff") return { key: "taskPlatforms.shortBackoff", tone: "warn" };
  if (monitor === "disabled") return { key: "taskPlatforms.monitorDisabled", tone: "muted" };
  if (monitor === "no-rooms") return { key: "taskPlatforms.monitorNoRooms", tone: "muted" };
  if (monitor === "all-paused") return { key: "taskPlatforms.monitorAllPaused", tone: "warn" };
  if (monitor === "checking") return { key: "taskPlatforms.monitorChecking", tone: "accent" };
  if (monitor === "unknown") return { key: "taskPlatforms.shortUnknown", tone: "warn" };
  if (monitor === "not-checked") return { key: "taskPlatforms.shortNotChecked", tone: "warn" };
  if (monitor === "first-pending") {
    return { key: "taskPlatforms.shortFirstPending", tone: "muted" };
  }
  if (recording.issueCount > 0) {
    const short = recordingShortText(recording);
    return { key: short.key, tone: "warn", count: short.count };
  }
  if (login === "none") {
    return { key: "taskPlatforms.shortAuthNonePolling", tone: "muted" };
  }
  return { key: "taskPlatforms.statusNoIssue", tone: "muted" };
}

export type CheckDisplayState = {
  lastAt: number | null;
  nextMode: "checking" | "countdown" | "none";
  nextSeconds: number | null;
};

export function checkDisplay(
  health: PlatformHealth,
  monitor: MonitorState,
  stale = false,
): CheckDisplayState {
  const nextSeconds =
    typeof health.nextCheckInSecs === "number" &&
    Number.isFinite(health.nextCheckInSecs) &&
    health.nextCheckInSecs >= 0
      ? Math.trunc(health.nextCheckInSecs)
      : null;
  // outcome-stale 在全局新鲜时只表示部分房间结果过期，其他房间的下次检查秒数仍然有效；
  // 全局 stale 由下面的 stale 参数统一屏蔽。
  const blocked = new Set<MonitorState>(["disabled", "no-rooms", "all-paused"]);
  let nextMode: CheckDisplayState["nextMode"] = "none";
  if (!stale && !blocked.has(monitor)) {
    if (health.checking && !isOutcomeProblemMonitor(monitor)) {
      nextMode = "checking";
    } else if (nextSeconds != null) {
      nextMode = "countdown";
    }
  }
  const lastAt =
    health.monitorEnabled === false || health.monitorEnabled === null
      ? null
      : typeof health.lastCheckedAt === "number" &&
          Number.isFinite(health.lastCheckedAt) &&
          health.lastCheckedAt > 0
        ? Math.trunc(health.lastCheckedAt)
        : null;
  return { lastAt, nextMode, nextSeconds };
}

export type RoomStateItem = {
  soopAccess?: RoomView["soopAccess"];
  soopMonitor?: IpcRoomState["soopMonitor"];
  id: string;
  label: string;
  title: string;
  roomKey: string;
  known: boolean;
  liveState: PlatformRoomLiveState;
  reason: PlatformRoomUnknownReason | null;
  route: PlatformRoomRoute;
  recording: boolean;
  checking: boolean;
  backoff: boolean;
  fromStates: boolean;
};

const PENDING_REASON_RANK: Record<PlatformRoomUnknownReason, number> = {
  failed: 0,
  throttled: 1,
  retry: 2,
  network: 3,
  stale: 4,
  disabled: 5,
  unavailable: 6,
  pending: 7,
  unknown: 8,
  paused: 9,
};

function roomStateSortRank(item: RoomStateItem): number {
  if (item.liveState === "unknown") {
    if (item.reason === "paused") return 20;
    return PENDING_REASON_RANK[item.reason ?? "unknown"] ?? 10;
  }
  return item.liveState === "live" ? 30 : 40;
}

function sortRoomStateItems(items: RoomStateItem[]): RoomStateItem[] {
  return items.sort(
    (a, b) =>
      roomStateSortRank(a) - roomStateSortRank(b) ||
      a.id.localeCompare(b.id) ||
      a.label.localeCompare(b.label),
  );
}

/**
 * 抽屉逐房清单：优先使用 roomStates（可定位房态、原因、最近实际检查路径与录制交集）；
 * 旧数据缺少 roomStates 时从房间快照与旧字段降级，路径/原因不可知则保持 unknown。
 */
export function roomStateItems(
  row: Pick<RealRowModel, "id" | "health" | "roomStates">,
  views: Record<string, RoomView>,
  options: { viewsUnavailable?: boolean } = {},
): { items: RoomStateItem[]; unavailable: boolean } {
  const viewsUnavailable = options.viewsUnavailable === true;
  const viewByRoom = new Map<string, RoomView>();
  if (!viewsUnavailable) {
    for (const view of Object.values(views)) {
      if (view?.room && view.room.platform === row.id && view.room.id) {
        viewByRoom.set(view.room.id, view);
      }
    }
  }
  const states = row.roomStates ?? normalizeRoomStates(row.health);
  const describe = (
    roomId: string,
    state: Pick<
      RoomStateItem,
      "liveState" | "reason" | "route" | "recording" | "checking" | "backoff" | "fromStates" | "soopMonitor"
    >,
  ): RoomStateItem => {
    const view = viewByRoom.get(roomId);
    const room = view?.room;
    const label =
      room?.hostName?.trim() || room?.title?.trim() || room?.roomKey?.trim() || roomId;
    return {
      id: roomId,
      label,
      title: room?.title?.trim() || "",
      roomKey: room?.roomKey?.trim() || "",
      known: Boolean(room),
      ...(view?.soopAccess ? { soopAccess: view.soopAccess } : {}),
      ...state,
    };
  };
  if (states) {
    const seen = new Set<string>();
    const items: RoomStateItem[] = states.map((state) => {
      seen.add(state.roomId);
      return describe(state.roomId, {
        ...(state.soopMonitor ? { soopMonitor: state.soopMonitor } : {}),
        liveState: state.liveState,
        reason: state.reason,
        route: state.route,
        recording: state.recording,
        checking: state.checking,
        backoff: state.backoff,
        fromStates: true,
      });
    });
    let missing = Math.max(0, nonNegativeCount(row.health.rooms) - states.length);
    for (const [roomId, view] of viewByRoom) {
      if (missing <= 0) break;
      if (seen.has(roomId)) continue;
      seen.add(roomId);
      missing -= 1;
      items.push(
        describe(roomId, {
          liveState: "unknown",
          reason: "unknown",
          route: "unknown",
          recording: view.recording != null,
          checking: false,
          backoff: false,
          fromStates: false,
        }),
      );
    }
    return { items: sortRoomStateItems(items), unavailable: false };
  }
  if (viewsUnavailable) return { items: [], unavailable: true };
  const legacyRooms = platformRooms(views, row.id);
  if (legacyRooms.length === 0) {
    return { items: [], unavailable: nonNegativeCount(row.health.rooms) > 0 };
  }
  const unconfirmedSet = new Set(unconfirmedRoomIds(row.health));
  const items = legacyRooms.map((room) => {
    const paused = room.monitorPaused;
    const unconfirmed = !paused && unconfirmedSet.has(room.id);
    const liveState: PlatformRoomLiveState =
      paused || unconfirmed ? "unknown" : room.isLive ? "live" : "offline";
    const reason: PlatformRoomUnknownReason | null = paused
      ? "paused"
      : unconfirmed
        ? "unknown"
        : null;
    return describe(room.id, {
      liveState,
      reason,
      route: "unknown",
      recording: views[room.id]?.recording != null,
      checking: false,
      backoff: false,
      fromStates: false,
    });
  });
  return { items: sortRoomStateItems(items), unavailable: false };
}

export function roomStateItemText(
  item: Pick<RoomStateItem, "liveState" | "reason">,
  translate: (key: string) => string,
  options: { includeReason?: boolean } = {},
): string {
  if (item.liveState === "live") return translate("taskPlatforms.roomLive");
  if (item.liveState === "offline") return translate("taskPlatforms.roomOffline");
  if (item.reason === "paused") return translate("taskPlatforms.roomPaused");
  const state = translate("taskPlatforms.roomUnconfirmed");
  if (options.includeReason === false) return state;
  return `${state} · ${roomReasonLabel(item.reason ?? "unknown", translate)}`;
}

/** 分批显示：返回下一批可见数量，绝不超出总数。 */
export function nextVisibleCount(current: number, total: number, page: number): number {
  const safeTotal = Math.max(0, Math.trunc(Number.isFinite(total) ? total : 0));
  const safePage = Math.max(1, Math.trunc(Number.isFinite(page) ? page : 1));
  const safeCurrent = Math.max(0, Math.trunc(Number.isFinite(current) ? current : 0));
  return Math.min(safeTotal, safeCurrent + safePage);
}

export type RealRowModel = {
  kind: "real";
  id: string;
  health: PlatformHealth;
  login: LoginState;
  monitor: MonitorState;
  outcome: MonitorOutcome | null;
  outcomePartial: boolean;
  quality: CheckMetrics;
  recording: RecordingHint;
  rooms: RoomCounts;
  roomStates: RoomStateView[] | null;
  roomReasons: RoomReasonSummary;
  checks: CheckDisplayState;
  stale: boolean;
  viewsUnavailable: boolean;
};

/** 混合异常时监控列用“部分…”短标签，避免把部分房间问题说成整平台。 */
export const PARTIAL_MONITOR_KEYS: Partial<Record<MonitorState, string>> = {
  "outcome-failed": "taskPlatforms.monitorPartialFailed",
  "outcome-throttled": "taskPlatforms.monitorPartialThrottled",
  "outcome-stale": "taskPlatforms.monitorPartialStale",
  "outcome-retry": "taskPlatforms.monitorPartialRetry",
  "outcome-unknown": "taskPlatforms.monitorPartialUnknown",
  "outcome-paused": "taskPlatforms.monitorPartialPaused",
};

/** 表格与抽屉共用同一监控状态显示口径：部分房间异常时使用“部分…”标签。 */
export function monitorDisplayText(
  row: Pick<RealRowModel, "monitor" | "outcomePartial">,
  translate: (key: string) => string,
): string {
  const partialKey = row.outcomePartial ? PARTIAL_MONITOR_KEYS[row.monitor] : undefined;
  return translate(partialKey ?? MONITOR_TEXT[row.monitor].key);
}

/**
 * 平台 monitorOutcome 是“最需关注结果”，不是全体房间结论；
 * 有逐房快照时，若受影响房间少于总房间数则标记为部分房间。
 */
export function monitorOutcomePartial(
  row: Pick<RealRowModel, "outcome" | "rooms" | "roomStates" | "roomReasons" | "stale">,
): boolean {
  // 全局快照过期是整页 stale，不能按逐房过期推算成“部分过期”。
  if (row.stale || !row.roomStates) return false;
  const outcome = row.outcome;
  if (!outcome || outcome === "ok") return false;
  const total = row.rooms.total;
  if (total <= 1) return false;
  // Rust outcome "paused" 来自未知房态的 network（网络暂停），不是用户暂停监控的 paused 列。
  if (outcome === "paused") {
    const networkPaused = row.roomReasons.counts.network ?? 0;
    return networkPaused > 0 && networkPaused < total;
  }
  const reasonByOutcome: Partial<Record<MonitorOutcome, PlatformRoomUnknownReason>> = {
    failed: "failed",
    throttled: "throttled",
    retry: "retry",
    stale: "stale",
    unknown: "unknown",
  };
  const reason = reasonByOutcome[outcome];
  if (!reason) return false;
  const affected = row.roomReasons.counts[reason] ?? 0;
  return affected > 0 && affected < total;
}

export function buildRealRows(
  platforms: readonly PlatformHealth[],
  running: readonly RunView[],
  views: Record<string, RoomView>,
  options: { stale?: boolean; viewsUnavailable?: boolean } = {},
): RealRowModel[] {
  const seen = new Set<string>();
  const rows: RealRowModel[] = [];
  const stale = options.stale === true;
  const viewsUnavailable = options.viewsUnavailable === true;
  for (const health of platforms) {
    const id = typeof health.platform === "string" ? health.platform.trim() : "";
    if (!id || seen.has(id)) continue;
    seen.add(id);
    const login = loginState(health);
    const monitor = monitorState(health, { stale });
    const quality = checkMetrics(health);
    const snapshot = roomSnapshot(health);
    const rooms = snapshot.counts;
    const roomStates = snapshot.states;
    const roomReasons = snapshot.reasons;
    const recording = recordingHint(
      id,
      health,
      running,
      viewsUnavailable ? {} : views,
      { viewsUnavailable, stale, roomStates },
    );
    const outcome: MonitorOutcome | null = stale ? "stale" : monitorOutcomeOf(health);
    const outcomePartial = monitorOutcomePartial({
      outcome,
      rooms,
      roomStates,
      roomReasons,
      stale,
    });
    rows.push({
      kind: "real",
      id,
      health,
      login,
      monitor,
      outcome,
      outcomePartial,
      quality,
      recording,
      rooms,
      roomStates,
      roomReasons,
      checks: checkDisplay(health, monitor, stale),
      stale,
      viewsUnavailable,
    });
  }
  return rows;
}

export type LiveUnknownReason = {
  key: string;
  params?: Record<string, number>;
  mixed?: boolean;
};

function legacyUnknownReasonKey(
  monitor: MonitorState,
  stale: boolean,
): string {
  const state = stale ? "outcome-stale" : monitor;
  switch (state) {
    case "disabled":
      return "taskPlatforms.unknownCauseDisabled";
    case "outcome-failed":
      return "taskPlatforms.unknownCauseFailed";
    case "outcome-throttled":
      return "taskPlatforms.unknownCauseThrottled";
    case "outcome-retry":
    case "backoff":
      return "taskPlatforms.unknownCauseRetry";
    case "outcome-unknown":
    case "unknown":
      return "taskPlatforms.unknownCauseUnknown";
    case "outcome-stale":
      return "taskPlatforms.unknownCauseStale";
    case "checking":
      return "taskPlatforms.unknownCauseChecking";
    case "not-checked":
      return "taskPlatforms.unknownCauseNotChecked";
    case "first-pending":
      return "taskPlatforms.unknownCauseFirstPending";
    default:
      return "taskPlatforms.unknownCausePending";
  }
}

/** 旧字段（无 roomStates）时的可能原因；不把平台最差说成所有房间的结论。 */
export function legacyUnknownReason(
  row: Pick<RealRowModel, "monitor" | "stale" | "roomReasons">,
): string {
  return legacyUnknownReasonKey(row.monitor, row.stale);
}

export function liveUnknownReason(
  row: Pick<RealRowModel, "monitor" | "stale" | "roomReasons" | "rooms">,
): LiveUnknownReason | null {
  if (row.roomReasons.available) {
    const entries = roomReasonEntries(row.roomReasons);
    if (entries.length === 0) return null;
    return {
      key: ROOM_REASON_KEYS[entries[0].reason],
      ...(entries.length > 1 ? { mixed: true } : {}),
    };
  }
  if (row.rooms.unknown <= 0) return null;
  return { key: legacyUnknownReasonKey(row.monitor, row.stale) };
}

export function liveUnknownReasonText(
  reason: LiveUnknownReason,
  translate: (key: string, params?: Record<string, string | number>) => string,
): string {
  return reason.params ? translate(reason.key, reason.params) : translate(reason.key);
}

export type PlatformSummary = {
  platformCount: number;
  authOk: number;
  authExpired: number;
  authSuspended: number;
  authNone: number;
  authUnknown: number;
  rooms: number;
  live: number;
  offline: number;
  unconfirmed: number;
  recording: number;
  paused: number;
  monitorAbnormal: number;
  monitorStale: number;
  /** 全局快照过期（整页 stale）的平台数；与逐房结果过期 monitorStale 区分。 */
  globalStale: number;
  monitorNoRooms: number;
  monitorAllPaused: number;
  monitorPending: number;
  monitorNotChecked: number;
  monitorChecking: number;
  autoOffCount: number;
  autoUnknownCount: number;
  totalChecks: number;
  totalOk: number;
  totalAlerts: number;
  totalThrottled: number;
  totalFailed: number;
  totalRetry: number;
  totalUnknown: number;
  successRate: number | null;
  recordingNormal: number;
  recordingDowngraded: number;
  recordingReconnecting: number;
  recordingRepair: number;
  recordingRoomUnconfirmed: number;
  recordingUnknown: number;
  recordingAbnormal: number;
  recordingIssues: number;
};

export function summarizeRows(realRows: readonly RealRowModel[]): PlatformSummary {
  let authOk = 0;
  let authExpired = 0;
  let authSuspended = 0;
  let authNone = 0;
  let authUnknown = 0;
  let rooms = 0;
  let live = 0;
  let offline = 0;
  let unconfirmed = 0;
  let recording = 0;
  let paused = 0;
  let monitorAbnormal = 0;
  let monitorStale = 0;
  let globalStale = 0;
  let monitorNoRooms = 0;
  let monitorAllPaused = 0;
  let monitorPending = 0;
  let monitorNotChecked = 0;
  let monitorChecking = 0;
  let autoOffCount = 0;
  let autoUnknownCount = 0;
  let totalChecks = 0;
  let totalOk = 0;
  let totalAlerts = 0;
  let totalThrottled = 0;
  let totalFailed = 0;
  let totalRetry = 0;
  let totalUnknown = 0;
  let recordingNormal = 0;
  let recordingDowngraded = 0;
  let recordingReconnecting = 0;
  let recordingRepair = 0;
  let recordingRoomUnconfirmed = 0;
  let recordingUnknown = 0;
  let recordingAbnormal = 0;
  let recordingIssues = 0;

  for (const row of realRows) {
    const health = row.health;
    if (row.login === "ok") authOk += 1;
    else if (row.login === "suspended") authSuspended += 1;
    else if (row.login === "expired") authExpired += 1;
    else if (row.login === "none") authNone += 1;
    else authUnknown += 1;
    rooms += row.rooms.total;
    live += row.rooms.live;
    offline += row.rooms.offline;
    unconfirmed += row.rooms.unknown;
    paused += row.rooms.paused;
    recording += nonNegativeCount(health.recording);
    if (row.monitor === "outcome-stale") monitorStale += 1;
    if (row.stale) globalStale += 1;
    if (row.monitor === "no-rooms") monitorNoRooms += 1;
    else if (row.monitor === "all-paused") monitorAllPaused += 1;
    else if (row.monitor === "first-pending") monitorPending += 1;
    else if (row.monitor === "not-checked") monitorNotChecked += 1;
    else if (row.monitor === "checking") monitorChecking += 1;
    if (isAdverseMonitor(row.monitor)) {
      monitorAbnormal += 1;
    }
    if (health.monitorEnabled === false) autoOffCount += 1;
    if (health.monitorEnabled == null) autoUnknownCount += 1;
    totalChecks += row.quality.count;
    totalOk += row.quality.ok;
    totalAlerts += row.quality.alerts;
    totalThrottled += row.quality.throttled;
    totalFailed += row.quality.failed;
    totalRetry += row.quality.retry;
    totalUnknown += row.quality.unknown;
    recordingNormal += row.recording.normal;
    recordingDowngraded += row.recording.downgraded;
    recordingReconnecting += row.recording.reconnecting;
    recordingRepair += row.recording.repair;
    recordingRoomUnconfirmed += row.recording.roomUnconfirmed;
    recordingUnknown += row.recording.unknown;
    recordingAbnormal += row.recording.abnormal;
    recordingIssues += row.recording.issueCount;
  }

  return {
    platformCount: realRows.length,
    authOk,
    authExpired,
    authSuspended,
    authNone,
    authUnknown,
    rooms,
    live,
    offline,
    unconfirmed,
    recording,
    paused,
    monitorAbnormal,
    monitorStale,
    globalStale,
    monitorNoRooms,
    monitorAllPaused,
    monitorPending,
    monitorNotChecked,
    monitorChecking,
    autoOffCount,
    autoUnknownCount,
    totalChecks,
    totalOk,
    totalAlerts,
    totalThrottled,
    totalFailed,
    totalRetry,
    totalUnknown,
    successRate: totalChecks > 0 ? (totalOk / totalChecks) * 100 : null,
    recordingNormal,
    recordingDowngraded,
    recordingReconnecting,
    recordingRepair,
    recordingRoomUnconfirmed,
    recordingUnknown,
    recordingAbnormal,
    recordingIssues,
  };
}

/** 概览表尾账号比例与顶部一致：只用账号状态已知的平台作分母，全部未知时显示 —。 */
export function overviewAuthRatio(
  summary: Pick<PlatformSummary, "platformCount" | "authOk" | "authUnknown">,
): { ok: number; known: number } | null {
  const known = Math.max(0, summary.platformCount - summary.authUnknown);
  if (summary.platformCount <= 0 || known <= 0) return null;
  return { ok: summary.authOk, known };
}

export type OverviewMonitorState =
  | "empty"
  | "stale"
  | "off"
  | "unknown"
  | "abnormal"
  | "no-rooms"
  | "all-paused"
  | "not-checked"
  | "pending"
  | "checking"
  | "anonymous"
  | "ok";

/**
 * 头部摘要与汇总只能使用可确认的状态：
 * 无房间、全部暂停、未检测、过期、未知账号、未登录匿名监控都不写成“账号/监控正常”。
 */
export function overviewMonitorState(summary: PlatformSummary): OverviewMonitorState {
  if (summary.platformCount <= 0) return "empty";
  if ((summary.globalStale ?? summary.monitorStale) >= summary.platformCount) return "stale";
  if (summary.autoOffCount > 0) return "off";
  if (summary.autoUnknownCount > 0 && summary.monitorAbnormal === 0) return "unknown";
  if (summary.monitorAbnormal > 0) return "abnormal";
  // 所有平台都没有房间才算无房间；只要存在房间且所有房间都暂停，即使另有空平台也属于全部暂停。
  if (summary.rooms <= 0) return "no-rooms";
  if (summary.paused >= summary.rooms) return "all-paused";
  if (summary.monitorNotChecked > 0) return "not-checked";
  if (summary.monitorPending > 0) return "pending";
  if (summary.monitorChecking > 0) return "checking";
  if (
    summary.authOk === 0 &&
    summary.authNone > 0 &&
    summary.authExpired === 0 &&
    summary.authSuspended === 0 &&
    summary.authUnknown === 0
  ) {
    return "anonymous";
  }
  return "ok";
}

export type OverviewMonitorPresentation = {
  state: OverviewMonitorState;
  headerKey: string;
  tone: Tone;
  count: number | null;
};

/** 头部状态与概览汇总共用一份类型化状态表，避免嵌套三元漂移。 */
export function overviewMonitorPresentation(
  summary: PlatformSummary,
): OverviewMonitorPresentation {
  const state = overviewMonitorState(summary);
  switch (state) {
    case "empty":
      return {
        state,
        headerKey: "taskPlatforms.headerNoPlatforms",
        tone: "muted",
        count: null,
      };
    case "stale":
      return {
        state,
        headerKey: "taskPlatforms.headerStale",
        tone: "warn",
        count: null,
      };
    case "off":
      return {
        state,
        headerKey: "taskPlatforms.headerMonitorOff",
        tone: "muted",
        count: null,
      };
    case "unknown":
      return {
        state,
        headerKey: "taskPlatforms.headerMonitorUnknown",
        tone: "muted",
        count: null,
      };
    case "abnormal":
      return {
        state,
        headerKey: "taskPlatforms.headerMonitorIssues",
        tone: "warn",
        count: summary.monitorAbnormal,
      };
    case "no-rooms":
      return {
        state,
        headerKey: "taskPlatforms.headerMonitorNoRooms",
        tone: "muted",
        count: null,
      };
    case "all-paused":
      return {
        state,
        headerKey: "taskPlatforms.headerMonitorAllPaused",
        tone: "muted",
        count: null,
      };
    case "not-checked":
      return {
        state,
        headerKey: "taskPlatforms.headerMonitorNotChecked",
        tone: "muted",
        count: summary.monitorNotChecked,
      };
    case "pending":
      return {
        state,
        headerKey: "taskPlatforms.headerMonitorPending",
        tone: "muted",
        count: summary.monitorPending,
      };
    case "checking":
      return {
        state,
        headerKey: "taskPlatforms.headerMonitorChecking",
        tone: "accent",
        count: summary.monitorChecking,
      };
    case "anonymous":
      return {
        state,
        headerKey: "taskPlatforms.headerMonitorAnonymous",
        tone: "muted",
        count: null,
      };
    default:
      return {
        state: "ok",
        headerKey: "taskPlatforms.headerMonitorOk",
        tone: "ok",
        count: null,
      };
  }
}

export type OverviewHeadlineItem = {
  key: string;
  tone: Tone;
  platform?: string;
  count?: number;
  fullKey?: string;
};

export type OverviewHeadlineOptions = {
  stale?: boolean;
  viewsUnavailable?: boolean;
};

const MONITOR_ISSUE: Partial<Record<MonitorState, { key: string; tone: Tone; reason?: PlatformRoomUnknownReason }>> = {
  "outcome-failed": { key: "taskPlatforms.headlineMonitorFailed", tone: "bad", reason: "failed" },
  "outcome-throttled": {
    key: "taskPlatforms.headlineMonitorThrottled",
    tone: "warn",
    reason: "throttled",
  },
  "outcome-retry": { key: "taskPlatforms.headlineMonitorRetry", tone: "warn", reason: "retry" },
  backoff: { key: "taskPlatforms.headlineMonitorRetry", tone: "warn" },
  "outcome-stale": { key: "taskPlatforms.headlineMonitorStale", tone: "warn", reason: "stale" },
};
const MONITOR_ISSUE_COUNT_KEY: Partial<Record<MonitorState, string>> = {
  "outcome-failed": "taskPlatforms.headlineMonitorFailedCount",
  "outcome-throttled": "taskPlatforms.headlineMonitorThrottledCount",
  "outcome-retry": "taskPlatforms.headlineMonitorRetryCount",
  "outcome-stale": "taskPlatforms.headlineMonitorStaleCount",
  "outcome-unknown": "taskPlatforms.headlineMonitorUnknownCount",
};
const MONITOR_MUTED: Partial<Record<MonitorState, string>> = {
  "outcome-unknown": "taskPlatforms.headlineMonitorUnknown",
  unknown: "taskPlatforms.headlineMonitorStateUnknown",
};
const MONITOR_NEUTRAL: Partial<Record<MonitorState, string>> = {
  disabled: "taskPlatforms.headlineMonitorOff",
  "first-pending": "taskPlatforms.headlineMonitorPending",
  "not-checked": "taskPlatforms.headlineMonitorNotChecked",
  checking: "taskPlatforms.headlineMonitorChecking",
  "outcome-paused": "taskPlatforms.headlineMonitorNetworkPaused",
  "all-paused": "taskPlatforms.headlineMonitorAllPaused",
  "no-rooms": "taskPlatforms.headlineMonitorNoRooms",
};
const RECORDING_ISSUES: Array<{ key: string; count: (row: RealRowModel) => number }> = [
  { key: "taskPlatforms.headlineRecDowngraded", count: (row) => row.recording.downgraded },
  { key: "taskPlatforms.headlineRecReconnecting", count: (row) => row.recording.reconnecting },
  { key: "taskPlatforms.headlineRecRepair", count: (row) => row.recording.repair },
  {
    key: "taskPlatforms.headlineRecRoomOffline",
    count: (row) => row.recording.roomOffline,
  },
  { key: "taskPlatforms.headlineRecRoomPaused", count: (row) => row.recording.roomPaused },
  {
    key: "taskPlatforms.headlineRecRoomUnconfirmed",
    count: (row) => row.recording.roomUnconfirmed,
  },
  {
    key: "taskPlatforms.headlineRecUnknown",
    count: (row) => (row.recording.unavailable ? row.recording.total : row.recording.unknown),
  },
];
const PRESENTATION_SPECIAL: Partial<
  Record<OverviewMonitorState, { key: string; tone: Tone; fullKey?: string }>
> = {
  off: { key: "taskPlatforms.headerMonitorOff", tone: "muted" },
  "no-rooms": { key: "taskPlatforms.headerMonitorNoRooms", tone: "muted" },
  "all-paused": { key: "taskPlatforms.headerMonitorAllPaused", tone: "muted" },
  anonymous: {
    key: "taskPlatforms.headerMonitorAnonymous",
    fullKey: "taskPlatforms.headerMonitorAnonymousFull",
    tone: "muted",
  },
};

function monitorIssueCount(
  row: RealRowModel,
  reason: PlatformRoomUnknownReason | undefined,
): number {
  if (!row.roomReasons.available || !reason) return 0;
  return row.roomReasons.counts[reason] ?? 0;
}

/**
 * 标题旁的一句话状态：先报具体平台的问题，再补特殊状态和轻量中性提示；
 * 有逐房快照时异常项带受影响房间数，避免把平台最差结果说成全部房间；
 * 暂停和未知不算故障，也不再堆叠笼统计数。
 */
export function overviewHeadlineItems(
  rows: readonly RealRowModel[],
  summary: PlatformSummary,
  options: OverviewHeadlineOptions = {},
): OverviewHeadlineItem[] {
  if (rows.length === 0) {
    return [{ key: "taskPlatforms.headerNoPlatforms", tone: "muted" }];
  }
  const presentation = overviewMonitorPresentation(summary);
  const staleAll = options.stale === true || presentation.state === "stale";
  const viewsUnavailable = options.viewsUnavailable === true;
  const items: OverviewHeadlineItem[] = [];
  const push = (
    key: string,
    tone: Tone,
    platform?: string,
    extra: Pick<OverviewHeadlineItem, "count" | "fullKey"> = {},
  ) => {
    items.push({ key, tone, ...(platform ? { platform } : {}), ...extra });
  };

  if (staleAll) push(presentation.headerKey, "warn");
  if (viewsUnavailable) push("taskPlatforms.headerViewsUnavailable", "warn");

  let hasIssues = false;
  for (const row of rows) {
    if (row.login === "suspended") {
      push("taskPlatforms.headlineLoginSuspended", "warn", row.id);
      hasIssues = true;
    } else if (row.login === "expired") {
      push("taskPlatforms.headlineLoginExpired", "bad", row.id);
      hasIssues = true;
    }
  }
  for (const row of rows) {
    if (staleAll && row.monitor === "outcome-stale") continue;
    const monitor = MONITOR_ISSUE[row.monitor];
    if (monitor) {
      const affected = monitorIssueCount(row, monitor.reason);
      const countKey = MONITOR_ISSUE_COUNT_KEY[row.monitor];
      if (affected > 0 && countKey) {
        push(countKey, monitor.tone, row.id, { count: affected });
      } else {
        push(monitor.key, monitor.tone, row.id);
      }
      hasIssues = true;
    } else if (row.roomReasons.available && row.roomReasons.counts.failed > 0) {
      // backend monitorOutcome 可能被 ok/paused 等更低优先级结果覆盖，逐房失败仍应可见。
      push("taskPlatforms.headlineMonitorFailedCount", "warn", row.id, {
        count: row.roomReasons.counts.failed,
      });
      hasIssues = true;
    }
  }
  if (!viewsUnavailable) {
    for (const category of RECORDING_ISSUES) {
      for (const row of rows) {
        const count = category.count(row);
        if (count > 0) {
          push(category.key, "warn", row.id, { count });
          hasIssues = true;
        }
      }
    }
  }
  for (const row of rows) {
    if (row.login === "unknown") {
      push("taskPlatforms.headlineLoginUnknown", "muted", row.id);
    }
    if (row.monitor === "outcome-unknown") {
      const affected = row.roomReasons.available ? row.roomReasons.counts.unknown : 0;
      if (affected > 0) {
        push("taskPlatforms.headlineMonitorUnknownCount", "muted", row.id, {
          count: affected,
        });
        continue;
      }
    }
    const monitorKey = MONITOR_MUTED[row.monitor];
    if (monitorKey) push(monitorKey, "muted", row.id);
  }
  if (hasIssues || staleAll || viewsUnavailable) return items;

  const allPaused = summary.rooms > 0 && summary.paused >= summary.rooms;
  const allNoRooms = summary.rooms <= 0;
  const allOff = summary.platformCount > 0 && summary.autoOffCount >= summary.platformCount;
  const guestOnly =
    summary.authOk === 0 &&
    summary.authNone > 0 &&
    summary.authExpired === 0 &&
    summary.authSuspended === 0 &&
    summary.authUnknown === 0;
  const neutral: OverviewHeadlineItem[] = [];
  for (const row of rows) {
    if (row.login === "unknown" || MONITOR_MUTED[row.monitor]) continue;
    const monitorKey = MONITOR_NEUTRAL[row.monitor];
    if (monitorKey) {
      if (
        (row.monitor === "disabled" && allOff) ||
        (row.monitor === "all-paused" && allPaused) ||
        (row.monitor === "no-rooms" && allNoRooms)
      ) {
        continue;
      }
      neutral.push({ key: monitorKey, platform: row.id, tone: "muted" });
      continue;
    }
    if (!allPaused && row.rooms.paused > 0) {
      neutral.push({
        key: "taskPlatforms.headlineMonitorPaused",
        platform: row.id,
        tone: "muted",
      });
    } else if (!allPaused && row.rooms.unknown > 0) {
      neutral.push({
        key: "taskPlatforms.headlineLiveUnknown",
        platform: row.id,
        count: row.rooms.unknown,
        tone: "muted",
      });
    }
  }
  if (!guestOnly) {
    for (const row of rows) {
      if (row.login === "none") {
        neutral.push({
          key: "taskPlatforms.headlinePlatformGuest",
          platform: row.id,
          tone: "muted",
        });
      }
    }
  }
  if (neutral.length === 0) {
    const special = PRESENTATION_SPECIAL[presentation.state];
    if (special) neutral.push({ ...special });
  }
  // 只有监控确实处于匿名轮询（presentation 判定为 anonymous）才写“访客模式/匿名监控中”；
  // 检测关闭、无房间、全暂停、过期、待首次检查等都不能宣称正在匿名监控。
  if (
    presentation.state === "anonymous" &&
    !neutral.some((item) => item.key === "taskPlatforms.headerMonitorAnonymous")
  ) {
    neutral.unshift({
      key: "taskPlatforms.headerMonitorAnonymous",
      fullKey: "taskPlatforms.headerMonitorAnonymousFull",
      tone: "muted",
    });
  }
  items.push(...neutral);
  if (items.length === 0) {
    items.push(
      summary.recording > 0
        ? { key: "taskPlatforms.headlineHealthy", tone: "ok" }
        : { key: "taskPlatforms.headlineHealthyIdle", tone: "ok" },
    );
  }
  return items;
}

export const OVERVIEW_HEADLINE_LIMIT = 3;

export type OverviewHeadlineSummary = {
  visible: OverviewHeadlineItem[];
  hidden: OverviewHeadlineItem[];
  overflowCount: number;
  total: number;
};

const HEADLINE_TONE_RANK: Record<Tone, number> = {
  bad: 0,
  warn: 1,
  accent: 2,
  muted: 3,
  ok: 4,
};

/**
 * 顶部摘要只展示重要性最高的前几项（错误 → 警告 → 提示），其余以计数收起；
 * 同一等级保持原有平台/类别顺序。完整列表仍由调用方放进 title 与可访问文本。
 */
export function overviewHeadlineSummary(
  items: readonly OverviewHeadlineItem[],
  limit = OVERVIEW_HEADLINE_LIMIT,
): OverviewHeadlineSummary {
  const safeLimit = Number.isFinite(limit)
    ? Math.max(0, Math.trunc(limit))
    : OVERVIEW_HEADLINE_LIMIT;
  const ordered = items
    .map((item, index) => ({ item, index }))
    .sort(
      (a, b) =>
        HEADLINE_TONE_RANK[a.item.tone] - HEADLINE_TONE_RANK[b.item.tone] ||
        a.index - b.index,
    )
    .map(({ item }) => item);
  return {
    visible: ordered.slice(0, safeLimit),
    hidden: ordered.slice(safeLimit),
    overflowCount: Math.max(0, ordered.length - safeLimit),
    total: ordered.length,
  };
}

export type OverviewModel = {
  rows: RealRowModel[];
  summary: PlatformSummary;
};

export function buildOverviewModel(
  center: TaskCenter,
  views: Record<string, RoomView>,
  options: { stale?: boolean; viewsUnavailable?: boolean } = {},
): OverviewModel {
  const rows = buildRealRows(center.platforms, center.running, views, options);
  return { rows, summary: summarizeRows(rows) };
}

export type RelatedRunItem = {
  run: RunView;
  group: "active" | "queued" | "history";
};

export type RelatedRuns = {
  items: RelatedRunItem[];
  active: number;
  queued: number;
  history: number;
};

/** 当前快照中的关联任务：进行中、排队中，以及 history 与 attentionRuns 按 id 去重后的历史。 */
export function relatedRunsFor(center: TaskCenter, platform: string): RelatedRuns {
  const seen = new Set<string>();
  const active: RunView[] = [];
  const queued: RunView[] = [];
  const history: RunView[] = [];
  for (const run of center.running) {
    if (!run || run.room?.platform !== platform || seen.has(run.id)) continue;
    seen.add(run.id);
    if (run.state === "queued") queued.push(run);
    else active.push(run);
  }
  const addHistory = (run: RunView | undefined | null) => {
    if (!run || !run.id || seen.has(run.id)) return;
    if (run.room?.platform !== platform) return;
    seen.add(run.id);
    history.push(run);
  };
  for (const run of center.history) addHistory(run);
  const attention: unknown = center.attentionRuns;
  if (Array.isArray(attention)) {
    for (const run of attention) addHistory(run as RunView);
  }
  const byStart = (a: RunView, b: RunView) =>
    b.startedAt - a.startedAt || a.id.localeCompare(b.id);
  const byEnd = (a: RunView, b: RunView) =>
    (b.endedAt ?? b.startedAt) - (a.endedAt ?? a.startedAt) || a.id.localeCompare(b.id);
  active.sort(byStart);
  queued.sort(byStart);
  history.sort(byEnd);
  return {
    items: [
      ...active.map((run): RelatedRunItem => ({ run, group: "active" })),
      ...queued.map((run): RelatedRunItem => ({ run, group: "queued" })),
      ...history.map((run): RelatedRunItem => ({ run, group: "history" })),
    ],
    active: active.length,
    queued: queued.length,
    history: history.length,
  };
}

export function platformRooms(
  views: Record<string, RoomView>,
  platform: string,
): RoomRecord[] {
  const seen = new Set<string>();
  const rooms: RoomRecord[] = [];
  for (const view of Object.values(views)) {
    const room = view?.room;
    if (!room || room.platform !== platform || seen.has(room.id)) continue;
    seen.add(room.id);
    rooms.push(room);
  }
  return rooms;
}

export type RoomDisplayState = "paused" | "unconfirmed" | "live" | "offline";

/** 暂停/未确认房间不冒充离线或在播。 */
export function roomStateKind(
  room: Pick<RoomRecord, "id" | "monitorPaused" | "isLive">,
  unconfirmedIds: Iterable<string> = [],
): RoomDisplayState {
  if (room.monitorPaused) return "paused";
  const blocked = new Set(unconfirmedIds);
  if (blocked.has(room.id)) return "unconfirmed";
  return room.isLive ? "live" : "offline";
}

export type UnconfirmedRoomItem = {
  id: string;
  label: string;
  known: boolean;
};

export function unconfirmedRoomItems(
  live: LiveInfo,
  rooms: readonly RoomRecord[],
): UnconfirmedRoomItem[] {
  const byId = new Map(rooms.map((room) => [room.id, room] as const));
  return live.unconfirmedIds.map((id) => {
    const room = byId.get(id);
    if (!room) return { id, label: id, known: false };
    const label = (room.hostName || room.title || room.roomKey || id).trim() || id;
    return { id, label, known: true };
  });
}

export function monitorOutcomeText(
  outcome: MonitorOutcome | null,
): { key: string; tone: Tone } {
  if (outcome == null) return { key: "taskPlatforms.outcomeNone", tone: "muted" };
  return MONITOR_OUTCOME_TEXT[outcome];
}

export function platformDisplayName(
  platform: string,
  translate: (key: string) => string,
): string {
  const id = String(platform ?? "").trim();
  if (!id) return "—";
  const key = `platformName.${id}`;
  const translated = translate(key);
  if (translated && translated !== key) return translated;
  const readable = id
    .split(/[_\-.\s]+/)
    .filter(Boolean)
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1))
    .join(" ");
  return readable || id;
}

export function formatClock(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds <= 0) return "—";
  const date = new Date(seconds * 1000);
  if (!Number.isFinite(date.getTime())) return "—";
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

export function formatDateTime(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds <= 0) return "—";
  const date = new Date(seconds * 1000);
  if (!Number.isFinite(date.getTime())) return "—";
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

export function formatPercent(rate: number | null | undefined): string {
  return rate != null && Number.isFinite(rate) ? `${rate.toFixed(1)}%` : "—";
}

export function formatLatency(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return "—";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  return `${(ms / 1000).toFixed(2)} s`;
}

export function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return "—";
  if (bytes < 1024) return `${Math.round(bytes)} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export function formatDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return "—";
  const total = Math.floor(ms / 1000);
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const pad = (value: number) => String(value).padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}

export function countText(value: unknown): string {
  const number = finiteNumber(value);
  return number == null ? "—" : String(Math.max(0, Math.trunc(number)));
}
