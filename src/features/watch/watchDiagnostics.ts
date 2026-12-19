/**
 * 观看端播放器诊断（纯逻辑模块）。
 *
 * 只记录可用于排查重载/计时问题的匿名信息：房间匿名代号、打开代次、播放器媒体代次、
 * 重载触发原因、播放状态、相对媒体位置与累计观看毫秒。绝不写入账号、房号、标题、
 * 播放地址、凭证、代理参数或弹幕。日常按状态变化汇总，不采集逐帧/逐样本事件。
 */

import type { WatchPlaybackState } from "./watchClock";

export type WatchReloadCause =
  | "open"
  | "source-change"
  | "quality-change"
  | "line-change"
  | "auto-reconnect"
  | "manual-retry"
  | "manual-reload"
  | "same-url-reload"
  | "watchdog-reload"
  | "hls-media-recovery"
  | "hls-network-recovery"
  | "manifest-retry";

export type SourceReloadSnapshot = {
  url: string | null;
  requestedQn: number;
  line: string | null;
  preferredLine: string | null;
  status: string;
  retryAt: number | null;
};

export type WatchDiagnosticKind = "bind" | "state" | "recovery" | "close";

export type WatchDiagnosticEvent = {
  sequence: number;
  kind: WatchDiagnosticKind;
  /** 房间匿名代号，不可反推原始 roomId。 */
  room: string;
  openGeneration: number;
  mediaGeneration: number;
  cause: WatchReloadCause | "state-change";
  state: WatchPlaybackState;
  mediaPosMs: number;
  elapsedMs: number;
};

export type WatchDiagnosticsOptions = {
  sink?: (event: WatchDiagnosticEvent) => void;
  maxEvents?: number;
};

export type WatchDiagnosticRecordInput = {
  roomId: string;
  openGeneration: number;
  mediaGeneration: number;
  cause: WatchReloadCause | "state-change";
  state: WatchPlaybackState;
  mediaPosMs?: number;
  elapsedMs?: number;
};

const FNV_OFFSET = 0x811c9dc5;
const FNV_PRIME = 0x01000193;

/** 固定 FNV-1a 32 位哈希，给日志一个稳定匿名代号，不暴露原始房间标识。 */
export function anonymousRoomCode(roomId: string): string {
  let hash = FNV_OFFSET;
  for (let index = 0; index < roomId.length; index += 1) {
    hash ^= roomId.charCodeAt(index);
    hash = Math.imul(hash, FNV_PRIME);
  }
  return "room-" + (hash >>> 0).toString(16).padStart(8, "0");
}

/**
 * 判定一次媒体实例重建的触发原因：
 * 显式操作意图（切画质/切线路/手动重试）优先；否则按地址、画质、线路、状态变化归类。
 */
export function classifySourceReload(
  previous: SourceReloadSnapshot | null,
  next: SourceReloadSnapshot,
  pending: WatchReloadCause | null = null,
  sawReconnectPlaceholder = false,
): WatchReloadCause {
  if (pending) return pending;
  if (!previous || !previous.url) return "open";
  if (next.requestedQn !== previous.requestedQn) return "quality-change";
  if (next.line !== previous.line || next.preferredLine !== previous.preferredLine) {
    return "line-change";
  }
  const wasWaiting =
    previous.status === "error" ||
    previous.status === "reconnecting" ||
    next.status === "error" ||
    next.status === "reconnecting";
  if (sawReconnectPlaceholder || (wasWaiting && next.url && next.url !== previous.url)) {
    return "auto-reconnect";
  }
  if (!next.url || next.url === previous.url) return "same-url-reload";
  return "source-change";
}

export class WatchDiagnostics {
  private readonly sink?: (event: WatchDiagnosticEvent) => void;
  private readonly maxEvents: number;
  private readonly events: WatchDiagnosticEvent[] = [];
  private readonly pendingReloads = new Map<string, WatchReloadCause>();
  private readonly lastStates = new Map<string, WatchPlaybackState>();
  private sequence = 0;

  constructor(options: WatchDiagnosticsOptions = {}) {
    this.sink = options.sink;
    const max = options.maxEvents ?? 200;
    this.maxEvents = Number.isFinite(max) && max > 0 ? Math.floor(max) : 200;
  }

  noteReloadIntent(roomId: string, cause: WatchReloadCause): void {
    if (!roomId || cause === "open") return;
    this.pendingReloads.set(roomId, cause);
  }

  clearReloadIntent(roomId: string): void {
    this.pendingReloads.delete(roomId);
  }

  consumeReloadIntent(roomId: string): WatchReloadCause | null {
    const cause = this.pendingReloads.get(roomId) ?? null;
    if (cause) this.pendingReloads.delete(roomId);
    return cause;
  }

  /** 房间被关闭/替换后丢弃未消费的操作意图，避免陈旧意图污染后续重开的重载原因。 */
  retainReloadIntents(roomIds: readonly string[]): void {
    const alive = new Set(roomIds);
    for (const roomId of [...this.pendingReloads.keys()]) {
      if (!alive.has(roomId)) this.pendingReloads.delete(roomId);
    }
  }

  private stateKey(roomId: string, openGeneration: number): string {
    return roomId + "|" + openGeneration;
  }

  private emit(
    kind: WatchDiagnosticKind,
    roomId: string,
    openGeneration: number,
    mediaGeneration: number,
    cause: WatchReloadCause | "state-change",
    state: WatchPlaybackState,
    mediaPosMs: number,
    elapsedMs: number,
  ): WatchDiagnosticEvent {
    this.sequence += 1;
    // 白名单构造字段：调用方传入的额外上下文不会进入诊断记录。
    const event: WatchDiagnosticEvent = {
      sequence: this.sequence,
      kind,
      room: anonymousRoomCode(roomId),
      openGeneration: Math.max(0, Math.floor(openGeneration)),
      mediaGeneration: Math.max(0, Math.floor(mediaGeneration)),
      cause,
      state,
      mediaPosMs: Number.isFinite(mediaPosMs) ? Math.max(0, Math.round(mediaPosMs)) : 0,
      elapsedMs: Number.isFinite(elapsedMs) ? Math.max(0, Math.round(elapsedMs)) : 0,
    };
    this.events.push(event);
    if (this.events.length > this.maxEvents) {
      this.events.splice(0, this.events.length - this.maxEvents);
    }
    try {
      this.sink?.(event);
    } catch {
      // 诊断通道自身失败不能影响播放/计时。
    }
    return event;
  }

  recordBind(input: {
    roomId: string;
    openGeneration: number;
    mediaGeneration: number;
    cause: WatchReloadCause;
    state?: WatchPlaybackState;
    mediaPosMs?: number;
    elapsedMs?: number;
  }): WatchDiagnosticEvent {
    const state = input.state ?? "idle";
    this.lastStates.set(this.stateKey(input.roomId, input.openGeneration), state);
    return this.emit(
      "bind",
      input.roomId,
      input.openGeneration,
      input.mediaGeneration,
      input.cause,
      state,
      input.mediaPosMs ?? 0,
      input.elapsedMs ?? 0,
    );
  }

  /** 只在播放状态真的变化时记录；重复的播放/采样事件不会刷屏。 */
  recordState(input: {
    roomId: string;
    openGeneration: number;
    mediaGeneration: number;
    state: WatchPlaybackState;
    mediaPosMs?: number;
    elapsedMs?: number;
    force?: boolean;
  }): WatchDiagnosticEvent | null {
    const key = this.stateKey(input.roomId, input.openGeneration);
    if (!input.force && this.lastStates.get(key) === input.state) return null;
    this.lastStates.set(key, input.state);
    return this.emit(
      "state",
      input.roomId,
      input.openGeneration,
      input.mediaGeneration,
      "state-change",
      input.state,
      input.mediaPosMs ?? 0,
      input.elapsedMs ?? 0,
    );
  }

  recordRecovery(input: {
    roomId: string;
    openGeneration: number;
    mediaGeneration: number;
    cause: WatchReloadCause;
    state: WatchPlaybackState;
    mediaPosMs?: number;
    elapsedMs?: number;
  }): WatchDiagnosticEvent {
    return this.emit(
      "recovery",
      input.roomId,
      input.openGeneration,
      input.mediaGeneration,
      input.cause,
      input.state,
      input.mediaPosMs ?? 0,
      input.elapsedMs ?? 0,
    );
  }

  recordClose(input: {
    roomId: string;
    openGeneration: number;
    mediaGeneration: number;
    state?: WatchPlaybackState;
    mediaPosMs?: number;
    elapsedMs?: number;
  }): WatchDiagnosticEvent {
    const state = input.state ?? "idle";
    this.lastStates.delete(this.stateKey(input.roomId, input.openGeneration));
    return this.emit(
      "close",
      input.roomId,
      input.openGeneration,
      input.mediaGeneration,
      "state-change",
      state,
      input.mediaPosMs ?? 0,
      input.elapsedMs ?? 0,
    );
  }

  getEvents(): readonly WatchDiagnosticEvent[] {
    return this.events;
  }

  clear(): void {
    this.events.length = 0;
    this.pendingReloads.clear();
    this.lastStates.clear();
  }
}
