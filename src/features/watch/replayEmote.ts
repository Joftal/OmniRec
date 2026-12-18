import type { EmoteFrames } from "../../lib/bindings/EmoteFrames";

export type ReplayEmote = {
  sheet?: {
    image: HTMLImageElement;
    metadata: Omit<EmoteFrames, "image">;
    totalMs: number;
  };
};

const FAILURE_COOLDOWN_MS = 10_000;

export type ReplayEmoteLoader = (url: string) => Promise<EmoteFrames>;
export type ReplayImageDecoder = (src: string) => Promise<HTMLImageElement>;
export type ReplayRemoteResolver = (url: string) => Promise<string>;

/** 历史帧图集通常是后端解码后的 data URL；若出现远端地址也必须先交给平台图片入口。 */
function isRemoteSource(src: string): boolean {
  return /^(https?:)?\/\//i.test(src.trim());
}

export function createReplayImageDecoder(resolveRemote?: ReplayRemoteResolver): ReplayImageDecoder {
  return async (src: string) => {
    let source = src;
    if (isRemoteSource(src)) {
      source = resolveRemote ? await resolveRemote(src) : "";
      if (!source) throw new Error("emote image unavailable");
    }
    const image = new Image();
    image.referrerPolicy = "no-referrer";
    image.src = source;
    await image.decode();
    return image;
  };
}

const defaultDecodeImage = createReplayImageDecoder();

// 当前画布共享同一 URL 的解码结果；在飞片段单独持有引用，淘汰缓存不会中断播放。
export class ReplayEmotes {
  private entries = new Map<string, ReplayEmote>();
  private failedUntil = new Map<string, number>();
  private pending = 0;
  private queue: Array<[string, ReplayEmote]> = [];
  private loading = new Set<string>();
  private pixels = 0;
  private disposed = false;
  private readonly onReady: () => void;
  private readonly fetchFrames: ReplayEmoteLoader;
  private readonly decodeImage: ReplayImageDecoder;
  private readonly now: () => number;

  constructor(
    onReady: () => void,
    fetchFrames: ReplayEmoteLoader,
    decodeImage: ReplayImageDecoder = defaultDecodeImage,
    now: () => number = () => Date.now(),
  ) {
    this.onReady = onReady;
    this.fetchFrames = fetchFrames;
    this.decodeImage = decodeImage;
    this.now = now;
  }

  get(url: string): ReplayEmote | undefined {
    const existing = this.entries.get(url);
    if (existing) {
      // Map 的插入顺序就是 LRU 顺序；命中后移到末尾，淘汰时先删最久未用。
      this.entries.delete(url);
      this.entries.set(url, existing);
      return existing;
    }
    const cooldownUntil = this.failedUntil.get(url);
    if (cooldownUntil !== undefined) {
      if (this.now() < cooldownUntil) return undefined;
      this.failedUntil.delete(url);
    }
    if (this.queue.length >= 64 || this.disposed) return;
    const entry: ReplayEmote = {};
    this.entries.set(url, entry);
    this.queue.push([url, entry]);
    this.loading.add(url);
    this.startNext();
    return entry;
  }

  private startNext() {
    if (this.pending >= 3 || this.disposed) return;
    const next = this.queue.shift();
    if (next) {
      this.pending++;
      void this.load(...next);
    }
  }

  private async load(url: string, entry: ReplayEmote) {
    try {
      const { image: src, ...metadata } = await this.fetchFrames(url);
      if (this.disposed) return;
      const image = await this.decodeImage(src);
      if (this.disposed) return;
      entry.sheet = { image, metadata, totalMs: metadata.durations.reduce((sum, ms) => sum + ms, 0) };
      this.pixels += image.naturalWidth * image.naturalHeight;
      this.failedUntil.delete(url);
      this.onReady();
    } catch {
      // 瞬时网络/解码失败退出缓存，允许冷却后重试，不再永久负缓存。
      if (this.entries.get(url) === entry) {
        this.entries.delete(url);
      }
      if (!this.disposed) {
        this.failedUntil.set(url, this.now() + FAILURE_COOLDOWN_MS);
      }
    } finally {
      this.pending--;
      this.loading.delete(url);
      this.startNext();
      for (const [key, value] of this.entries) {
        if (this.entries.size <= 64 && this.pixels <= 6_000_000) break;
        if (key === url || this.loading.has(key)) continue;
        this.entries.delete(key);
        if (value.sheet) this.pixels -= value.sheet.image.naturalWidth * value.sheet.image.naturalHeight;
      }
    }
  }

  dispose() {
    this.disposed = true;
    this.entries.clear();
    this.failedUntil.clear();
    this.queue.length = 0;
    this.loading.clear();
  }
}

export function paintReplayEmote(
  ctx: CanvasRenderingContext2D, sheet: NonNullable<ReplayEmote["sheet"]>,
  age: number, x: number, y: number, width: number, height: number,
) {
  const { metadata, totalMs } = sheet;
  let time = Math.max(0, age) % totalMs;
  const last = metadata.durations.length - 1;
  let frame = 0;
  if (metadata.loops !== null && age >= totalMs * metadata.loops) {
    frame = last;
  } else {
    while (frame < last && time >= metadata.durations[frame]) {
      time -= metadata.durations[frame++];
    }
  }
  const sx = (frame % metadata.columns) * metadata.width;
  const sy = Math.floor(frame / metadata.columns) * metadata.height;
  ctx.drawImage(sheet.image, sx, sy, metadata.width, metadata.height, x, y, width, height);
}
