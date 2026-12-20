/**
 * 本地回放连续观看追踪（纯逻辑，不依赖 DOM/React）。
 *
 * 以整段毫秒为坐标：记录当前未中断的连续播放段 [runStartMs, runEndMs]，
 * 以及从整段 0 开始无缺口覆盖到的 coveredToMs。只有自动续窗才把相邻窗口接成
 * 同一连续段；seek、重播、错误、新播放会话都会撤销完成态，缺文件或旧事件不能
 * 借历史完成结果跳过重合。
 */

/** 起点/窗口衔接/尾部覆盖允许的毫秒误差。 */
export const CONTINUITY_EPSILON_MS = 200;
/** 最后窗口自然播完时，最后一次 timeupdate 到片尾允许的间隔。 */
export const END_GAP_TOLERANCE_MS = 600;
const PROGRESS_BACK_TOLERANCE_MS = 500;
const PLAY_JUMP_TOLERANCE_MS = 500;

/** HLS 有时先从 0 起播，再自行对齐到第一帧。只接受窗口开头的微调。 */
export function isInitialFrameAlignment(
  positionSec: number, previousSec: number, requestedSec: number | null,
): boolean {
  return requestedSec === null && previousSec >= 0 && previousSec <= positionSec &&
    positionSec * 1000 <= PLAY_JUMP_TOLERANCE_MS;
}

export type ContinuousWatchRange = {
  /** 当前连续播放段起点（整段毫秒）。 */
  startMs: number;
  /** 当前连续播放段已到达的终点。 */
  endMs: number;
  /** 从整段 0 开始无缺口连续覆盖到的位置。 */
  coveredToMs: number;
  playing: boolean;
  /** 已自然播完整段，且当前连续尾部范围可用于跳过判定。 */
  completed: boolean;
};

export type ClipWatchUpdate = {
  playbackId: string;
  /** null 表示当前连续观看已中断（seek/重播/加载失败等）。 */
  range: ContinuousWatchRange | null;
};

export type ClipFinishedInfo = {
  playbackId: string;
  durationMs: number;
  /** 只有从 0 连续看完且尾部无缺口时才为 true。 */
  completed: boolean;
  /** 本次连续播放到结尾的尾部范围；未形成有效连续段时为 null。 */
  tailStartMs: number | null;
  tailEndMs: number | null;
  coveredToMs: number;
};

export type BeginPlaybackInput = {
  playbackId: string;
  durationMs: number;
  startTimelineMs: number;
  /** 同地址重新定位时保留已覆盖的历史；新开片段/新实例传 false。 */
  preserveCoverage?: boolean;
  /** 仅手动切段时，已在上一段完整看过的前缀。 */
  watchedPrefixMs?: number;
};

export type WindowEndResult = {
  update: ClipWatchUpdate;
  /** 只在最后窗口自然结束时给出；内部续窗为 null。 */
  finished: ClipFinishedInfo | null;
};

function clampMs(value: number, durationMs: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.min(Math.max(0, value), Math.max(0, durationMs));
}

type PendingWindow = {
  playbackId: string;
  expectedStartMs: number;
  /** 仅当窗口首尾足够相邻时，下一窗口才可接续当前连续段。 */
  carry: boolean;
};

export class ClipContinuityTracker {
  private playbackId = "";
  private durationMs = 0;
  private runStartMs: number | null = null;
  private runEndMs = 0;
  private coveredToMs = 0;
  private playing = false;
  private seeking = false;
  private completed = false;
  private coverageAfterCompleted = false;
  private pendingWindow: PendingWindow | null = null;

  /** 新窗口/新播放实例生效。匹配上一窗口的自动衔接时保留连续段，否则重置。 */
  beginPlayback(input: BeginPlaybackInput): ClipWatchUpdate {
    const durationMs = Number.isFinite(input.durationMs) ? Math.max(0, input.durationMs) : 0;
    const startMs = clampMs(input.startTimelineMs, durationMs);
    const pending = this.pendingWindow;
    this.pendingWindow = null;
    const carried =
      pending !== null &&
      pending.carry &&
      pending.playbackId === input.playbackId &&
      this.playbackId === input.playbackId &&
      !this.completed &&
      this.runStartMs !== null &&
      Math.abs(pending.expectedStartMs - startMs) <= CONTINUITY_EPSILON_MS;

    if (carried) {
      this.durationMs = durationMs;
      this.runEndMs = Math.min(durationMs, Math.max(this.runEndMs, startMs));
      this.playing = false;
      this.seeking = false;
      this.completed = false;
      this.coverageAfterCompleted = false;
      this.updateCoverage();
      return this.makeUpdate();
    }

    const keepCoverage = Boolean(input.preserveCoverage) && this.playbackId === input.playbackId && !this.completed;
    this.playbackId = input.playbackId;
    this.durationMs = durationMs;
    const prefix = clampMs(input.watchedPrefixMs ?? 0, durationMs);
    this.coveredToMs = keepCoverage ? Math.min(this.coveredToMs, durationMs)
      : Math.abs(startMs - prefix) <= 1 ? prefix : 0;
    this.runStartMs = startMs;
    this.runEndMs = startMs;
    this.playing = false;
    this.seeking = false;
    this.completed = false;
    this.coverageAfterCompleted = false;
    this.updateCoverage();
    return this.makeUpdate();
  }

  /** 真实开始/恢复播放（暂停后恢复不打断连续段）。 */
  play(positionMs: number): ClipWatchUpdate {
    const pos = clampMs(positionMs, this.durationMs);
    this.seeking = false;
    if (this.completed) {
      // 播完后再次播放属于重播：旧的连续完成资格与覆盖进度清零。
      this.completed = false;
      this.coveredToMs = 0;
      this.runStartMs = pos;
      this.runEndMs = pos;
    } else if (this.runStartMs === null) {
      this.runStartMs = pos;
      this.runEndMs = pos;
    } else if (
      pos < this.runStartMs - PLAY_JUMP_TOLERANCE_MS ||
      pos > this.runEndMs + PLAY_JUMP_TOLERANCE_MS
    ) {
      this.runStartMs = pos;
      this.runEndMs = pos;
    } else if (pos > this.runEndMs) {
      this.runEndMs = pos;
    }
    this.playing = true;
    this.coverageAfterCompleted = false;
    this.updateCoverage();
    return this.makeUpdate();
  }

  /** 播放中的进度采样；暂停、缓冲或 seeking 期间不推进连续尾部。 */
  progress(positionMs: number): ClipWatchUpdate {
    if (!this.playing || this.seeking || this.runStartMs === null || this.completed) {
      return this.makeUpdate();
    }
    const pos = clampMs(positionMs, this.durationMs);
    if (pos < this.runStartMs - PROGRESS_BACK_TOLERANCE_MS) {
      this.runStartMs = pos;
      this.runEndMs = pos;
    } else if (pos > this.runEndMs) {
      // 未收到 seeking 的前进视为持续播放（含后台节流后补采）；真正跳转由 seeking/seeked 处理。
      this.runEndMs = pos;
    }
    this.updateCoverage();
    return this.makeUpdate();
  }

  pause(): ClipWatchUpdate {
    this.playing = false;
    return this.makeUpdate();
  }

  /** seek 开始立即撤销完成资格，页面无需等到 seeked 才失效。 */
  seekStart(): ClipWatchUpdate {
    this.pendingWindow = null;
    if (this.completed) this.coverageAfterCompleted = true;
    this.completed = false;
    this.playing = false;
    this.seeking = true;
    this.runStartMs = null;
    this.runEndMs = 0;
    return this.makeUpdate();
  }

  seeked(positionMs: number, stillPlaying: boolean): ClipWatchUpdate {
    const pos = clampMs(positionMs, this.durationMs);
    const restartFromCompleted = this.coverageAfterCompleted;
    this.coverageAfterCompleted = false;
    this.seeking = false;
    this.completed = false;
    // 看完后的回拖：之前 0..pos 已经看过，但 pos 之后必须重新连续看完。
    if (restartFromCompleted) this.coveredToMs = pos;
    this.runStartMs = pos;
    this.runEndMs = pos;
    this.playing = Boolean(stillPlaying);
    this.updateCoverage();
    return this.makeUpdate();
  }

  /** 加载/解码出错等中断：清空完成资格与待衔接窗口。 */
  interrupt(): ClipWatchUpdate {
    this.pendingWindow = null;
    this.playing = false;
    this.seeking = false;
    this.completed = false;
    this.coverageAfterCompleted = false;
    this.runStartMs = null;
    this.runEndMs = 0;
    this.coveredToMs = 0;
    return this.makeUpdate();
  }

  /**
   * 当前播放窗口自然播到末端。
   * nextStartMs 为 null 表示最后窗口真正播完；否则仅登记内部续窗，不报告整段完成。
   */
  endWindow(endMs: number, nextStartMs: number | null): WindowEndResult {
    const target = nextStartMs === null ? this.durationMs : clampMs(endMs, this.durationMs);
    const valid =
      this.runStartMs !== null &&
      !this.seeking &&
      !this.completed &&
      target >= this.runStartMs - END_GAP_TOLERANCE_MS &&
      target >= this.runEndMs - END_GAP_TOLERANCE_MS &&
      target <= this.runEndMs + END_GAP_TOLERANCE_MS;
    this.playing = false;

    if (!valid) {
      this.runStartMs = null;
      this.runEndMs = 0;
      this.completed = false;
      this.pendingWindow =
        nextStartMs === null
          ? null
          : { playbackId: this.playbackId, expectedStartMs: nextStartMs, carry: false };
      return {
        update: this.makeUpdate(),
        finished: nextStartMs === null ? this.finishedInfo(false, null, null) : null,
      };
    }

    const runStartMs = this.runStartMs as number;
    this.runEndMs = Math.min(this.durationMs, Math.max(this.runEndMs, target));
    this.updateCoverage();
    if (nextStartMs === null) {
      this.completed = this.coveredToMs >= this.durationMs - 0.5 && this.runEndMs >= this.durationMs - 0.5;
      this.pendingWindow = null;
      return {
        update: this.makeUpdate(),
        finished: this.finishedInfo(this.completed, runStartMs, this.runEndMs),
      };
    }

    // 窗口间存在真实缺口时，不把缺口并入连续观看范围。
    if (Math.abs(nextStartMs - this.runEndMs) <= CONTINUITY_EPSILON_MS) {
      this.pendingWindow = { playbackId: this.playbackId, expectedStartMs: nextStartMs, carry: true };
    } else {
      this.runStartMs = null;
      this.runEndMs = 0;
      this.completed = false;
      this.pendingWindow = { playbackId: this.playbackId, expectedStartMs: nextStartMs, carry: false };
    }
    return { update: this.makeUpdate(), finished: null };
  }

  private updateCoverage() {
    if (this.runStartMs === null) return;
    if (this.runStartMs <= this.coveredToMs + CONTINUITY_EPSILON_MS && this.runEndMs > this.coveredToMs) {
      this.coveredToMs = Math.min(this.durationMs, this.runEndMs);
    }
  }

  private snapshot(): ContinuousWatchRange | null {
    if (this.runStartMs === null) return null;
    return {
      startMs: this.runStartMs,
      endMs: this.runEndMs,
      coveredToMs: this.coveredToMs,
      playing: this.playing,
      completed: this.completed,
    };
  }

  private makeUpdate(): ClipWatchUpdate {
    return { playbackId: this.playbackId, range: this.snapshot() };
  }

  private finishedInfo(
    completed: boolean,
    tailStartMs: number | null,
    tailEndMs: number | null,
  ): ClipFinishedInfo {
    return {
      playbackId: this.playbackId,
      durationMs: this.durationMs,
      completed,
      tailStartMs,
      tailEndMs,
      coveredToMs: this.coveredToMs,
    };
  }
}

/**
 * 校验后端确认的安全重合能否用于本次跳转。
 * 必须严格小于新片时长，且旧片尾部 [duration-overlap, duration] 已被当前连续段覆盖。
 */
export function resolveSafeOverlapMs(
  candidateMs: number,
  watched: { durationMs: number; tailStartMs: number; tailEndMs: number },
  nextDurationMs: number,
): number {
  if (!Number.isFinite(candidateMs) || candidateMs <= 0) return 0;
  if (!Number.isFinite(watched.durationMs) || watched.durationMs <= 0) return 0;
  if (!Number.isFinite(nextDurationMs) || nextDurationMs <= 0) return 0;
  // 向下取整，避免把后端确认的安全位置向上舍入而多跳。
  const overlapMs = Math.floor(candidateMs);
  if (overlapMs <= 0 || overlapMs >= nextDurationMs) return 0;
  const toleranceMs = 0.5;
  if (overlapMs > watched.durationMs + toleranceMs) return 0;
  if (watched.tailEndMs < watched.durationMs - toleranceMs) return 0;
  if (watched.tailStartMs > watched.durationMs - overlapMs + toleranceMs) return 0;
  return overlapMs;
}

export function formatOverlapSeconds(overlapMs: number): string {
  if (!Number.isFinite(overlapMs) || overlapMs <= 0) return "0";
  return String(Number((overlapMs / 1000).toFixed(2)));
}
