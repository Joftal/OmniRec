/**
 * 298 同场连播（纯逻辑，不依赖 DOM/React）。
 *
 * 自动切段只信完整分组里的 clipIndex 相邻关系，不按列表位置、筛选、分页或标题猜测。
 * 每次自然看完只允许发起一次请求；用户回拖/重播/手动换段/切版本/关闭播放器或
 * 关闭开关时通过 gate.invalidate() 废弃在途请求，提交前再核对播放实例与文件版本。
 */
import type { ClipFinishedInfo } from "./clipContinuity";

export type AutoNextVariant = "main" | "source" | "burn";

export type AutoNextClip = {
  id: string;
  groupId?: string | null;
  clipIndex: number;
  clipCount?: number | null;
  startedAt?: number;
  durationMs?: number;
  size?: number;
  hasFile: boolean;
  status?: string | null;
  postState?: string | null;
  path?: string;
  sourcePath?: string | null;
  sourceDeleted?: boolean;
  hasSource?: boolean;
  burnPath?: string | null;
  burnState?: string | null;
  hasBurn?: boolean;
};

export type AutoNextResolution<T extends AutoNextClip = AutoNextClip> =
  | { kind: "next"; clip: T }
  | { kind: "missing"; reason: "absent" | "gap" | "not-ready"; nextClipId?: string }
  | { kind: "stop"; reason: "last" | "single" | "unreliable" | "not-found" };

export type AutoNextNotice = {
  kind: "missing" | "failed";
  playbackId: string;
};

export type AutoNextCurrent<T extends AutoNextClip = AutoNextClip> = {
  playbackId: string;
  itemId: string;
  variant: AutoNextVariant;
  version: string;
  item: T;
};

// 与 local.rs 的 should_persist 保持一致。播放器仍用容器实测时长，
// 分段元数据只同步回写值，否则连播复查会把毫秒取整差异误判成文件变更。
export function clipWithPlaybackDuration<T extends { durationMs: number }>(
  clip: T,
  variant: AutoNextVariant,
  measuredMs: number,
): T {
  if (variant !== "main" || !(measuredMs > 0)) return clip;
  if (clip.durationMs > 0 && Math.abs(measuredMs - clip.durationMs) < 500) return clip;
  return { ...clip, durationMs: measuredMs };
}

/** 只使用稳定、与播放版本相关的字段判断当前文件版本是否变化。 */
export function autoNextClipVersion(clip: AutoNextClip): string {
  return JSON.stringify([
    clip.id,
    clip.path ?? "",
    clip.size,
    clip.durationMs,
    clip.hasFile === true,
    clip.status ?? "",
    clip.postState ?? "",
    clip.sourceDeleted === true,
    clip.hasSource === true,
    clip.sourcePath ?? "",
    clip.burnState ?? "",
    clip.hasBurn === true,
    clip.burnPath ?? "",
  ]);
}

/** 仍在写入或主文件尚未就绪的条目不能自动接着播。 */
export function isAutoNextClipReady(clip: AutoNextClip): boolean {
  if (!clip.hasFile) return false;
  if (clip.status && clip.status !== "finished") return false;
  if (clip.postState && clip.postState !== "done") return false;
  return true;
}

export function pickAutoNextVariant(
  current: AutoNextVariant,
  next: AutoNextClip,
): AutoNextVariant {
  if (current === "burn" && next.hasBurn) return "burn";
  if (current === "source" && next.hasSource) return "source";
  return "main";
}

function groupOf(clip: AutoNextClip): string {
  return clip.groupId || clip.id;
}

/**
 * 从完整分组解析紧邻的下一段。
 * - 单段/导入/合并成片（独立分组）和高置信度存疑分组静默停止；
 * - 当前段之后的紧邻片号缺失或未就绪返回 missing，即使更后面的 C 存在也绝不跳过；
 * - 已到本组最后一个原段返回 stop(last)。
 */
export function resolveSameGroupNext<T extends AutoNextClip>(
  groupId: string,
  clips: readonly T[],
  currentId: string,
): AutoNextResolution<T> {
  if (!groupId || clips.length === 0) return { kind: "stop", reason: "unreliable" };
  if (clips.some((clip) => !clip.id || groupOf(clip) !== groupId)) {
    return { kind: "stop", reason: "unreliable" };
  }
  const matches = clips.filter((clip) => clip.id === currentId);
  if (matches.length === 0) return { kind: "stop", reason: "not-found" };
  if (matches.length > 1) return { kind: "stop", reason: "unreliable" };
  if (clips.some((clip) => !Number.isInteger(clip.clipIndex) || clip.clipIndex < 0)) {
    return { kind: "stop", reason: "unreliable" };
  }
  const ordered = [...clips].sort(
    (a, b) => a.clipIndex - b.clipIndex || (a.startedAt ?? 0) - (b.startedAt ?? 0),
  );
  if (ordered.some((clip, index) => index > 0 && clip.clipIndex === ordered[index - 1].clipIndex)) {
    return { kind: "stop", reason: "unreliable" };
  }
  // clipCount 来自完整分组计数；与实际行数不一致说明分组可能不完整或被改写。
  const declaredCounts = ordered
    .map((clip) => clip.clipCount)
    .filter((count): count is number => typeof count === "number" && Number.isFinite(count) && count > 0);
  if (
    declaredCounts.some((count) => count !== declaredCounts[0]) ||
    (declaredCounts.length > 0 && (declaredCounts[0] !== ordered.length || declaredCounts[0] < 1))
  ) {
    return { kind: "stop", reason: "unreliable" };
  }
  const declaredCount = declaredCounts[0] ?? ordered.length;
  if (ordered.length === 1) return { kind: "stop", reason: "single" };

  const currentPos = ordered.findIndex((clip) => clip.id === currentId);
  if (currentPos < 0) return { kind: "stop", reason: "not-found" };
  // 当前段之前必须是从 0 开始的完整连续片序；否则分组本身存疑，不猜下一段。
  for (let index = 0; index <= currentPos; index += 1) {
    if (ordered[index].clipIndex !== index) return { kind: "stop", reason: "unreliable" };
  }
  const current = ordered[currentPos];
  const expected = current.clipIndex + 1;
  const next = ordered[currentPos + 1];
  if (!next) {
    if (declaredCount > expected) return { kind: "missing", reason: "absent" };
    return { kind: "stop", reason: "last" };
  }
  if (next.clipIndex > expected) {
    return { kind: "missing", reason: "gap", nextClipId: next.id };
  }
  if (next.clipIndex !== expected) return { kind: "stop", reason: "unreliable" };
  if (next.id === current.id) return { kind: "stop", reason: "unreliable" };
  if (!isAutoNextClipReady(next)) {
    return { kind: "missing", reason: "not-ready", nextClipId: next.id };
  }
  return { kind: "next", clip: next };
}

export function sortAutoNextClips<T extends AutoNextClip>(clips: readonly T[]): T[] {
  return [...clips].sort(
    (a, b) => a.clipIndex - b.clipIndex || (a.startedAt ?? 0) - (b.startedAt ?? 0),
  );
}

export type AutoNextGateToken = {
  serial: number;
  epoch: number;
  playbackId: string;
  groupId: string;
  previousItemId: string;
  previousVariant: AutoNextVariant;
  previousVersion: string;
  finished: ClipFinishedInfo;
};

/** 每次自然播完最多发起一次自动切段；invalidations 让旧响应/旧媒体事件直接失效。 */
export class SameGroupAutoNextGate {
  private epoch = 0;
  private serial = 0;
  private handled: ClipFinishedInfo | null = null;

  begin(input: {
    enabled: boolean;
    finished: ClipFinishedInfo | null;
    current: AutoNextCurrent | null;
  }): AutoNextGateToken | null {
    const { enabled, finished, current } = input;
    if (!enabled || !finished || !current) return null;
    if (!finished.completed || finished.tailStartMs === null || finished.tailEndMs === null) {
      return null;
    }
    if (finished.playbackId !== current.playbackId) return null;
    if (current.itemId !== current.item.id) return null;
    if (this.handled === finished) return null;
    this.handled = finished;
    this.serial += 1;
    return {
      serial: this.serial,
      epoch: this.epoch,
      playbackId: current.playbackId,
      groupId: groupOf(current.item),
      previousItemId: current.itemId,
      previousVariant: current.variant,
      previousVersion: current.version,
      finished,
    };
  }

  /** 用户操作、播放中断、关闭播放器或关闭连播时调用。 */
  invalidate(): void {
    this.epoch += 1;
  }

  isActive(input: {
    token: AutoNextGateToken;
    enabled: boolean;
    finished: ClipFinishedInfo | null;
    current: AutoNextCurrent | null;
  }): boolean {
    const { token, enabled, finished, current } = input;
    if (!enabled || !current || !finished) return false;
    if (token.epoch !== this.epoch) return false;
    if (finished !== token.finished) return false;
    if (current.playbackId !== token.playbackId) return false;
    if (current.itemId !== token.previousItemId || current.item.id !== token.previousItemId) {
      return false;
    }
    if (current.variant !== token.previousVariant) return false;
    if (current.version !== token.previousVersion) return false;
    if (groupOf(current.item) !== token.groupId) return false;
    return true;
  }
}

export type AutoNextSwitchContext = {
  token: AutoNextGateToken;
  nextVersion: string;
  isActive: () => boolean;
};

export type AutoNextRequestInput<T extends AutoNextClip> = {
  gate: SameGroupAutoNextGate;
  isEnabled: () => boolean;
  getCurrent: () => AutoNextCurrent<T> | null;
  getFinished: (playbackId: string) => ClipFinishedInfo | null;
  loadGroup: (groupId: string) => Promise<T[]>;
  onGroupLoaded?: (groupId: string, clips: T[]) => void;
  openNext: (next: T, context: AutoNextSwitchContext) => Promise<void> | void;
  onNotice: (notice: AutoNextNotice) => void;
};

/**
 * handleClipFinished 与 switchClip 之间的明确自动切段请求：
 * 开始前占用本次完成事件，读取完整分组并校验相邻关系；任何等待返回后都先核对
 * 开关、播放实例、当前段、文件版本和最新操作，最后由 switchClip 在真正提交前再次核对。
 */
export async function requestSameGroupAutoNext<T extends AutoNextClip>(
  input: AutoNextRequestInput<T>,
): Promise<void> {
  const { gate, isEnabled, getCurrent, getFinished, loadGroup, onGroupLoaded, openNext, onNotice } = input;
  const current = getCurrent();
  const finished = current ? getFinished(current.playbackId) : null;
  const token = gate.begin({ enabled: isEnabled(), finished, current });
  if (!token) return;

  const isActive = (): boolean => {
    const live = getCurrent();
    const liveFinished = live ? getFinished(live.playbackId) : null;
    return gate.isActive({
      token,
      enabled: isEnabled(),
      finished: liveFinished,
      current: live,
    });
  };

  let clips: T[];
  try {
    clips = await loadGroup(token.groupId);
  } catch {
    if (isActive()) onNotice({ kind: "failed", playbackId: token.playbackId });
    return;
  }
  if (!isActive()) return;
  const previous = clips.find((clip) => clip.id === token.previousItemId);
  if (!previous || !isAutoNextClipReady(previous) || autoNextClipVersion(previous) !== token.previousVersion) {
    onNotice({ kind: "missing", playbackId: token.playbackId });
    return;
  }
  onGroupLoaded?.(token.groupId, clips);
  const resolution = resolveSameGroupNext(token.groupId, clips, token.previousItemId);
  if (!isActive()) return;
  if (resolution.kind === "missing") {
    onNotice({ kind: "missing", playbackId: token.playbackId });
    return;
  }
  if (resolution.kind !== "next") return;

  const next = resolution.clip;
  const context: AutoNextSwitchContext = {
    token,
    nextVersion: autoNextClipVersion(next),
    isActive,
  };
  try {
    await openNext(next, context);
  } catch {
    if (isActive()) onNotice({ kind: "failed", playbackId: token.playbackId });
  }
}
