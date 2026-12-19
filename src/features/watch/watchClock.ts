/**
 * 直播观看计时（纯逻辑模块，供 WatchPage/Player 与回归单测共用）。
 *
 * 计时属于「本次打开的房间」：按 roomId + 打开代次保存累计毫秒，与播放器媒体实例
 * （url / reloadKey 重建）解耦。媒体实例只负责把播放/暂停/等待/跳转/速率等事件与
 * 单调时间、当前媒体位置喂给房间时钟；旧媒体实例迟到的回调会被代次校验丢弃。
 *
 * 只累计真正播放的时间：连续播放段内同时受「单调经过时间」和「正向媒体位置 / 速率」
 * 限制，按连续段结算，保留毫秒余量，不依赖回调次数加一。
 */

export type WatchPlaybackState =
  | "idle"
  | "playing"
  | "paused"
  | "buffering"
  | "seeking"
  | "error"
  | "ended"
  | "closed";

export type WatchClockNow = () => number;

export type WatchClockStoreOptions = {
  now?: WatchClockNow;
};

/** 媒体时间回退容差（秒）：小于该值的抖动按正常进度处理。 */
const REWIND_EPSILON_SEC = 0.001;
/** 媒体进度明显超过墙钟进度时视为追帧/跳转（毫秒）。 */
const FORWARD_JUMP_TOLERANCE_MS = 1_000;
/** 两次采样间隔超过该值视为后台节流/休眠后返回，结算后重建基准（毫秒）。 */
const THROTTLED_GAP_MS = 5_000;

export function defaultMonotonicNow(): number {
  const perf = globalThis.performance;
  if (perf && typeof perf.now === "function") return perf.now();
  return Date.now();
}

function finiteNumber(value: number, fallback: number): number {
  return Number.isFinite(value) ? value : fallback;
}

function normalizeRate(rate: number | undefined, fallback = 1): number {
  if (rate === undefined || !Number.isFinite(rate) || rate <= 0) return fallback;
  return rate;
}

type Segment = {
  wallMs: number;
  mediaSec: number;
  rate: number;
  lastWallMs: number;
  lastMediaSec: number;
};

export type MediaClockBinding = {
  readonly room: RoomWatchClock;
  readonly openGeneration: number;
  readonly mediaGeneration: number;
  readonly active: boolean;
  play(nowMs: number, mediaSec: number, rate?: number): number;
  sample(nowMs: number, mediaSec: number, rate?: number): number;
  waiting(nowMs: number, mediaSec?: number, rate?: number): number;
  pause(nowMs: number, mediaSec?: number, rate?: number): number;
  seekStart(nowMs: number): number;
  seeked(nowMs: number, mediaSec: number, rate: number, stillPlaying: boolean): number;
  rateChange(nowMs: number, mediaSec: number, rate: number): number;
  error(nowMs: number, mediaSec?: number, rate?: number): number;
  ended(nowMs: number, mediaSec?: number, rate?: number): number;
  detach(nowMs?: number, mediaSec?: number, rate?: number): number;
};

export class RoomWatchClock {
  readonly roomId: string;
  readonly openGeneration: number;
  private closed = false;
  private settledMs = 0;
  private peakMs = 0;
  private segment: Segment | null = null;
  private playing = false;
  private seeking = false;
  private state: WatchPlaybackState = "idle";
  private mediaGeneration = 0;
  private bindingToken = 0;
  private activeToken: number | null = null;

  constructor(roomId: string, openGeneration: number) {
    this.roomId = roomId;
    this.openGeneration = openGeneration;
  }

  getState(): WatchPlaybackState {
    return this.state;
  }

  getMediaGeneration(): number {
    return this.mediaGeneration;
  }

  isClosed(): boolean {
    return this.closed;
  }

  elapsedMs(): number {
    if (!Number.isFinite(this.settledMs) || !Number.isFinite(this.peakMs)) return 0;
    return Math.max(0, this.settledMs, this.peakMs);
  }

  private isTokenActive(token: number): boolean {
    return !this.closed && this.activeToken === token;
  }

  private commitPotential(potentialMs: number): void {
    const safe = Number.isFinite(potentialMs) ? Math.max(0, potentialMs) : 0;
    const next = Math.max(this.settledMs + safe, this.peakMs);
    this.settledMs = next;
    this.peakMs = Math.max(this.peakMs, next);
  }

  private potentialFor(segment: Segment, wallMs: number, mediaSec: number): number {
    const wallDelta = Math.max(0, finiteNumber(wallMs, segment.wallMs) - segment.wallMs);
    const mediaDelta = ((finiteNumber(mediaSec, segment.mediaSec) - segment.mediaSec) / segment.rate) * 1000;
    if (!Number.isFinite(mediaDelta) || mediaDelta <= 0) return 0;
    return Math.max(0, Math.min(wallDelta, mediaDelta));
  }

  private settleSegment(segment: Segment, wallMs: number, mediaSec: number): void {
    this.commitPotential(this.potentialFor(segment, wallMs, mediaSec));
    this.segment = null;
  }

  private settleLastTrusted(): void {
    const segment = this.segment;
    if (!segment) return;
    this.settleSegment(segment, segment.lastWallMs, segment.lastMediaSec);
  }

  private anchor(nowMs: number, mediaSec: number, rate: number): void {
    const safeNow = finiteNumber(nowMs, 0);
    const safeMedia = Math.max(0, finiteNumber(mediaSec, 0));
    this.segment = {
      wallMs: safeNow,
      mediaSec: safeMedia,
      rate: normalizeRate(rate),
      lastWallMs: safeNow,
      lastMediaSec: safeMedia,
    };
  }

  private sampleActive(nowMs: number, mediaSec: number, rate: number): number {
    if (!this.playing || this.seeking) return this.elapsedMs();
    const now = finiteNumber(nowMs, 0);
    const media = Math.max(0, finiteNumber(mediaSec, 0));
    const nextRate = normalizeRate(rate);
    if (!this.segment) {
      // 恢复后的第一份样本只建立基准，不把空档算进去。
      this.anchor(now, media, nextRate);
      return this.elapsedMs();
    }
    const segment = this.segment;

    // 单调时钟回退（休眠唤醒/系统改时钟）：结算到最后可信点后重建基准。
    if (now < segment.lastWallMs) {
      this.settleSegment(segment, segment.lastWallMs, segment.lastMediaSec);
      this.anchor(now, media, nextRate);
      return this.elapsedMs();
    }

    // 媒体时间回退（拖动/追帧重置）：只结算到最后一份可信样本，重建基准。
    if (media + REWIND_EPSILON_SEC < segment.lastMediaSec) {
      this.settleSegment(segment, segment.lastWallMs, segment.lastMediaSec);
      this.anchor(now, media, nextRate);
      return this.elapsedMs();
    }

    // 变速：先按旧速率结算到当前点，再按新速率重建基准。
    if (Math.abs(nextRate - segment.rate) > 1e-9) {
      const trustedMedia =
        media + REWIND_EPSILON_SEC < segment.mediaSec ? segment.lastMediaSec : media;
      this.settleSegment(segment, now, trustedMedia);
      this.anchor(now, trustedMedia, nextRate);
      return this.elapsedMs();
    }

    const wallDelta = Math.max(0, now - segment.wallMs);
    const progressMs = Math.max(0, ((media - segment.mediaSec) / segment.rate) * 1000);
    const sampleGap = Math.max(0, now - segment.lastWallMs);

    // 直播追帧/跳转：正向进度远超墙钟经过时间，只结算到最后可信样本 + 本采样间隔
    // 内有上限的播放时长，跳转跨度不计；先结算再重建基准。
    if (progressMs > wallDelta + FORWARD_JUMP_TOLERANCE_MS) {
      const trustedPotential = this.potentialFor(
        segment,
        segment.lastWallMs,
        segment.lastMediaSec,
      );
      const sinceLastMedia = Math.max(
        0,
        ((media - segment.lastMediaSec) / segment.rate) * 1000,
      );
      const sinceLastWall = Math.max(0, now - segment.lastWallMs);
      this.commitPotential(trustedPotential + Math.min(sinceLastWall, sinceLastMedia));
      this.anchor(now, media, nextRate);
      return this.elapsedMs();
    }

    const potential = Math.min(wallDelta, progressMs);
    segment.lastWallMs = now;
    segment.lastMediaSec = media;

    // 后台/最小化导致定时器降频：用同一媒体实例的连续进度补回有证据的播放时长，
    // 并重建基准，避免把跨段空档或休眠时间带入后续采样。
    if (sampleGap > THROTTLED_GAP_MS) {
      this.commitPotential(potential);
      this.anchor(now, media, nextRate);
      return this.elapsedMs();
    }

    this.peakMs = Math.max(this.peakMs, this.settledMs + potential);
    return this.elapsedMs();
  }

  private freezeAt(
    nowMs: number,
    mediaSec: number | undefined,
    rate: number | undefined,
    state: WatchPlaybackState,
  ): number {
    const segment = this.segment;
    if (segment) {
      const hasSample = mediaSec !== undefined && Number.isFinite(mediaSec);
      const media = hasSample ? Math.max(0, mediaSec) : segment.lastMediaSec;
      const rewound =
        !hasSample ||
        media + REWIND_EPSILON_SEC < segment.lastMediaSec ||
        media + REWIND_EPSILON_SEC < segment.mediaSec;
      if (rewound) {
        this.settleSegment(segment, segment.lastWallMs, segment.lastMediaSec);
      } else {
        void rate;
        this.settleSegment(segment, finiteNumber(nowMs, segment.lastWallMs), media);
      }
    }
    this.segment = null;
    this.playing = false;
    this.seeking = state === "seeking";
    this.state = state;
    return this.elapsedMs();
  }

  private settleActiveBinding(): void {
    this.settleLastTrusted();
    this.segment = null;
    this.playing = false;
    this.seeking = false;
    this.activeToken = null;
    if (this.state === "playing" || this.state === "buffering" || this.state === "seeking") {
      this.state = "idle";
    }
  }

  bindMedia(): MediaClockBinding {
    if (this.closed) {
      const frozen = this.elapsedMs();
      const noop = () => frozen;
      return {
        room: this,
        openGeneration: this.openGeneration,
        mediaGeneration: this.mediaGeneration,
        active: false,
        play: noop,
        sample: noop,
        waiting: noop,
        pause: noop,
        seekStart: noop,
        seeked: noop,
        rateChange: noop,
        error: noop,
        ended: noop,
        detach: noop,
      };
    }
    this.settleActiveBinding();
    this.mediaGeneration += 1;
    const mediaGeneration = this.mediaGeneration;
    const token = ++this.bindingToken;
    this.activeToken = token;
    const active = () => this.isTokenActive(token);
    return {
      room: this,
      openGeneration: this.openGeneration,
      mediaGeneration,
      get active() {
        return active();
      },
      play: (nowMs, mediaSec, rate) => this.applyPlay(token, nowMs, mediaSec, rate),
      sample: (nowMs, mediaSec, rate) => this.applySample(token, nowMs, mediaSec, rate),
      waiting: (nowMs, mediaSec, rate) =>
        this.applyFreeze(token, nowMs, mediaSec, rate, "buffering"),
      pause: (nowMs, mediaSec, rate) =>
        this.applyFreeze(token, nowMs, mediaSec, rate, "paused"),
      seekStart: (nowMs) => {
        void nowMs;
        return this.applySeekStart(token);
      },
      seeked: (nowMs, mediaSec, rate, stillPlaying) =>
        this.applySeeked(token, nowMs, mediaSec, rate, stillPlaying),
      rateChange: (nowMs, mediaSec, rate) =>
        this.applyRateChange(token, nowMs, mediaSec, rate),
      error: (nowMs, mediaSec, rate) =>
        this.applyFreeze(token, nowMs, mediaSec, rate, "error"),
      ended: (nowMs, mediaSec, rate) =>
        this.applyFreeze(token, nowMs, mediaSec, rate, "ended"),
      detach: (nowMs, mediaSec, rate) => this.applyDetach(token, nowMs, mediaSec, rate),
    };
  }

  private applyPlay(token: number | null, nowMs: number, mediaSec: number, rate?: number): number {
    if (token === null || !this.isTokenActive(token)) return this.elapsedMs();
    const nextRate = normalizeRate(rate);
    if (this.segment && this.playing && !this.seeking) {
      return this.sampleActive(nowMs, mediaSec, nextRate);
    }
    this.seeking = false;
    this.playing = true;
    this.state = "playing";
    this.anchor(nowMs, mediaSec, nextRate);
    return this.elapsedMs();
  }

  private applySample(token: number | null, nowMs: number, mediaSec: number, rate?: number): number {
    if (token === null || !this.isTokenActive(token)) return this.elapsedMs();
    if (!this.playing) return this.elapsedMs();
    return this.sampleActive(nowMs, mediaSec, rate ?? this.segment?.rate ?? 1);
  }

  private applyFreeze(
    token: number | null,
    nowMs: number,
    mediaSec: number | undefined,
    rate: number | undefined,
    state: WatchPlaybackState,
  ): number {
    if (token === null || !this.isTokenActive(token)) return this.elapsedMs();
    return this.freezeAt(nowMs, mediaSec, rate, state);
  }

  private applySeekStart(token: number | null): number {
    if (token === null || !this.isTokenActive(token)) return this.elapsedMs();
    // 拖动/追帧开始时只能结算到最后一份可信样本，不能把跳转后的新位置当成已播放内容。
    this.settleLastTrusted();
    this.segment = null;
    this.playing = false;
    this.seeking = true;
    this.state = "seeking";
    return this.elapsedMs();
  }

  private applySeeked(
    token: number | null,
    nowMs: number,
    mediaSec: number,
    rate: number,
    stillPlaying: boolean,
  ): number {
    if (token === null || !this.isTokenActive(token)) return this.elapsedMs();
    this.seeking = false;
    if (stillPlaying) {
      this.playing = true;
      this.state = "playing";
      this.anchor(nowMs, mediaSec, rate);
    } else {
      this.playing = false;
      this.state = "paused";
      this.segment = null;
    }
    return this.elapsedMs();
  }

  private applyRateChange(token: number | null, nowMs: number, mediaSec: number, rate: number): number {
    if (token === null || !this.isTokenActive(token)) return this.elapsedMs();
    const nextRate = normalizeRate(rate);
    const segment = this.segment;
    if (!segment) return this.elapsedMs();
    const media = Math.max(0, finiteNumber(mediaSec, segment.lastMediaSec));
    const trustedMedia =
      media + REWIND_EPSILON_SEC < segment.lastMediaSec ? segment.lastMediaSec : media;
    this.settleSegment(segment, finiteNumber(nowMs, segment.lastWallMs), trustedMedia);
    if (this.playing && !this.seeking) {
      this.anchor(nowMs, trustedMedia, nextRate);
    }
    return this.elapsedMs();
  }

  private applyDetach(
    token: number | null,
    nowMs: number | undefined,
    mediaSec: number | undefined,
    rate: number | undefined,
  ): number {
    if (token === null || !this.isTokenActive(token)) return this.elapsedMs();
    const segment = this.segment;
    if (segment) {
      const safeNow = nowMs !== undefined && Number.isFinite(nowMs) ? nowMs : segment.lastWallMs;
      const hasSample = mediaSec !== undefined && Number.isFinite(mediaSec);
      const media = hasSample ? Math.max(0, mediaSec) : segment.lastMediaSec;
      const rewound =
        !hasSample ||
        media + REWIND_EPSILON_SEC < segment.lastMediaSec ||
        media + REWIND_EPSILON_SEC < segment.mediaSec;
      if (rewound) {
        this.settleSegment(segment, segment.lastWallMs, segment.lastMediaSec);
      } else {
        void rate; // 结算只使用段内速率，避免变速事件丢失时错误放大进度。
        this.settleSegment(segment, safeNow, media);
      }
    }
    this.segment = null;
    this.playing = false;
    this.seeking = false;
    this.activeToken = null;
    if (this.state === "playing" || this.state === "buffering" || this.state === "seeking") {
      this.state = "idle";
    }
    return this.elapsedMs();
  }

  close(nowMs?: number): void {
    if (this.closed) return;
    this.settleLastTrusted();
    this.segment = null;
    this.playing = false;
    this.seeking = false;
    this.activeToken = null;
    this.closed = true;
    this.state = "closed";
    void nowMs;
  }
}

/**
 * 房间打开代次与媒体实例代次的集中管理。
 * - ensureOpen 幂等复用当前房间代次；
 * - openRoom 强制结束旧代次并创建新代次；
 * - syncRooms 关闭已不在布局中的房间，新房间从零开始；
 * - closeAll 在离开观看页时结束所有计时。
 */
export class WatchClockStore {
  private readonly nowFn: WatchClockNow;
  private readonly active = new Map<string, RoomWatchClock>();
  private nextGeneration = 0;

  constructor(options: WatchClockStoreOptions = {}) {
    this.nowFn = options.now ?? defaultMonotonicNow;
  }

  now(): number {
    return this.nowFn();
  }

  private createRoom(roomId: string): RoomWatchClock {
    this.nextGeneration += 1;
    const clock = new RoomWatchClock(roomId, this.nextGeneration);
    this.active.set(roomId, clock);
    return clock;
  }

  ensureOpen(roomId: string): RoomWatchClock {
    const existing = this.active.get(roomId);
    if (existing && !existing.isClosed()) return existing;
    return this.createRoom(roomId);
  }

  openRoom(roomId: string): RoomWatchClock {
    this.closeRoom(roomId);
    return this.createRoom(roomId);
  }

  closeRoom(roomId: string): boolean {
    const clock = this.active.get(roomId);
    if (!clock) return false;
    clock.close(this.now());
    this.active.delete(roomId);
    return true;
  }

  syncRooms(roomIds: readonly string[]): void {
    const desired = new Set<string>();
    for (const roomId of roomIds) {
      if (roomId) desired.add(roomId);
    }
    for (const roomId of [...this.active.keys()]) {
      if (!desired.has(roomId)) this.closeRoom(roomId);
    }
    for (const roomId of desired) {
      this.ensureOpen(roomId);
    }
  }

  closeAll(): void {
    const now = this.now();
    for (const clock of this.active.values()) clock.close(now);
    this.active.clear();
  }

  get(roomId: string): RoomWatchClock | undefined {
    const clock = this.active.get(roomId);
    return clock && !clock.isClosed() ? clock : undefined;
  }

  isOpen(roomId: string): boolean {
    return this.get(roomId) !== undefined;
  }

  activeRoomIds(): string[] {
    return [...this.active.keys()];
  }

  getElapsedMs(roomId: string): number {
    return this.get(roomId)?.elapsedMs() ?? 0;
  }
}
