import type { TaskCenter } from "../../lib/bindings/TaskCenter";
import type { TaskLoadKind } from "./taskLoadScheduler.ts";

/** 无录制活动时，任务页轮询最多每隔这么久刷新一次房间快照。 */
export const ROOM_VIEWS_REFRESH_MS = 15_000;

type PollingCenter = Pick<TaskCenter, "running" | "platforms" | "summary"> | null | undefined;

function count(value: number | null | undefined): number {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? value : 0;
}

/**
 * 房间录制快照（用于停录确认、实时时长/降档/等待状态与平台录制健康）在存在任何
 * 活动录制时必须随每轮快照刷新，不能为了省一次 roomsList 让房态/录制快照变旧。
 */
export function centerNeedsFreshRoomViews(center: PollingCenter): boolean {
  if (!center) return true;
  if (
    Array.isArray(center.running) &&
    center.running.some(
      (run) =>
        run.state === "recording" ||
        (Array.isArray(run.tasks) &&
          run.tasks.some(
            (task) =>
              task.kind === "record" &&
              (task.state === "running" || task.state === "queued"),
          )),
    )
  ) {
    return true;
  }
  if (
    Array.isArray(center.platforms) &&
    center.platforms.some((platform) => count(platform.recording) > 0)
  ) {
    return true;
  }
  return count(center.summary?.recording) > 0;
}

export type RoomViewsFetchDecision = {
  kind: TaskLoadKind;
  viewsLoaded: boolean;
  center: PollingCenter;
  lastRoomsFetchAt: number | null;
  now: number;
  /** 窗口从隐藏恢复后，下一次读取必须补一次房间快照，不能沿用过期本地快照。 */
  visibilityRestored: boolean;
};

/**
 * 任务页轮询是否需要伴随读取 roomsList：
 * - 首载、手动刷新、事件刷新、加载更多与可见性恢复始终刷新；
 * - 尚未成功读取过房间快照时持续重试；
 * - 任何录制活动期间每轮刷新，保持停录/录制状态新鲜；
 * - 纯历史/待处理空闲轮询按较长间隔刷新，避免每 2 秒重复读取全量房间。
 */
export function shouldFetchRoomViews(input: RoomViewsFetchDecision): boolean {
  if (input.visibilityRestored) return true;
  if (input.kind !== "poll") return true;
  if (!input.viewsLoaded) return true;
  if (centerNeedsFreshRoomViews(input.center)) return true;
  if (input.lastRoomsFetchAt === null) return true;
  return input.now - input.lastRoomsFetchAt >= ROOM_VIEWS_REFRESH_MS;
}

export type IdleTaskLoadOutcome<Center, Merge, Rooms> =
  | { stale: true }
  | {
      stale: false;
      centerResult: PromiseSettledResult<Center>;
      mergeResult: PromiseSettledResult<Merge>;
      roomsResult: PromiseSettledResult<Rooms> | "skipped";
    };

/**
 * 空闲轮询的两阶段读取：先并行取任务中心与合并待办，再仅在该请求仍挂载、未被更新
 * 响应取代且窗口可见时按需补读 roomsList。等待期间离开/过期/隐藏都不会追加房间请求。
 */
export async function fetchIdleTaskPageData<Center, Merge, Rooms>(options: {
  fetchCenter: () => Promise<Center>;
  fetchMerge: () => Promise<Merge>;
  fetchRooms: () => Promise<Rooms>;
  isMounted: () => boolean;
  isStale: () => boolean;
  isHidden: () => boolean;
  shouldFetchRooms: (freshCenter: Center | null) => boolean;
}): Promise<IdleTaskLoadOutcome<Center, Merge, Rooms>> {
  const [centerResult, mergeResult] = await Promise.allSettled([
    options.fetchCenter(),
    options.fetchMerge(),
  ]);
  if (!options.isMounted() || options.isStale()) return { stale: true };
  const freshCenter = centerResult.status === "fulfilled" ? centerResult.value : null;
  const roomsNow = !options.isHidden() && options.shouldFetchRooms(freshCenter);
  if (!roomsNow) {
    return { stale: false, centerResult, mergeResult, roomsResult: "skipped" };
  }
  const [roomsResult] = await Promise.allSettled([options.fetchRooms()]);
  return { stale: false, centerResult, mergeResult, roomsResult };
}

export type RoomViewsRestoreToken = {
  /** 本次读取发起时窗口是否可见。 */
  startedVisible: boolean;
  /** 发起时的隐藏代次；每次隐藏都会递增，防止隐藏前请求回来清掉恢复标记。 */
  startEpoch: number;
  currentEpoch: number;
  hiddenNow: boolean;
};

/**
 * 只有当房间快照是在当前可见周期内发起并完成时，才允许清除“恢复后必须补读”标记；
 * 隐藏前发起的慢请求即使成功完成，也不能清掉隐藏期间设置的标记，恢复后仍需补新快照。
 */
export function canSettleRoomViewsRestore(token: RoomViewsRestoreToken): boolean {
  return (
    token.startedVisible &&
    token.startEpoch === token.currentEpoch &&
    !token.hiddenNow
  );
}
