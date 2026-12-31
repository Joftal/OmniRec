import { useCallback, useEffect, useSyncExternalStore } from "react";
import { invoke } from "./invoke";
import { subscribeProxy } from "./proxy";

/**
 * 远端图片统一入口：
 * - 头像和封面始终申请本机静态小图。仅原图（如弹幕表情）在确认代理关闭时直连；
 * - 代理开启或配置读取异常：批量向本机回环图片通道申请短期地址，失败返回空串（调用方显示占位）；
 * - 启动状态未知：先等 proxy 快照，绝不提前返回原地址抢跑。
 * 可信本地缩略图由调用方直接显示，不要经过本函数。
 */

/** 后端资源寿命 300s，前端提前 30s 重签并留出余量。 */
const SIGNED_TTL_MS = 270_000;
const REFRESH_LEAD_MS = 30_000;
const FIRST_SNAPSHOT_TIMEOUT_MS = 4000;
const INVOKE_TIMEOUT_MS = 8000;
const BATCH_SIZE = 200;
const MAX_SIGNED_ENTRIES = 1024;
const MAX_RESIGN_PER_GENERATION = 2;
const PREVIEW_RETRY_MS = 60_000;

type EntryLike = {
  platform?: string;
  purpose?: string;
  state?: string;
  code?: string | null;
  targetId?: string | null;
  host?: string | null;
  port?: number | null;
};

type RuntimeLike = {
  configRevision?: number;
  enabled?: boolean;
  platforms?: readonly string[];
  error?: string | null;
  entries?: readonly EntryLike[];
};

type Snapshot = {
  known: boolean;
  proxied: boolean;
  signature: string;
  generation: number;
};

export type PreviewKind = "avatar" | "cover" | "detail";
type ImageKind = "original" | PreviewKind;

type SignedEntry = {
  kind: ImageKind;
  url: string;
  expiresAt: number;
  platform: string;
  target: string;
  generation: number;
};

type PendingItem = {
  kind: ImageKind;
  platform: string;
  url: string;
  generation: number;
  resolve: (value: string) => void;
};

const UNKNOWN: Snapshot = { known: false, proxied: true, signature: "", generation: 0 };
let snapshot: Snapshot = UNKNOWN;
const signed = new Map<string, SignedEntry>();
/** 回环签发地址 → 缓存键，用于捕获图片加载失败（410 过期/版本失效）后重签。 */
const urlIndex = new Map<string, string>();
const resignCounts = new Map<string, number>();
const inflight = new Map<string, Promise<string>>();
const pending: PendingItem[] = [];
let flushScheduled = false;
let subscribed = false;
let snapshotWaiters: Array<() => void> = [];
const listeners = new Map<string, Set<() => void>>();
const renewals = new WeakMap<SignedEntry, { timer: ReturnType<typeof setTimeout>; count: number }>();
let errorCaptureInstalled = false;

function signedKey(platform: string, target: string, generation: number, kind: ImageKind): string {
  return `${generation}\n${kind}\n${platform}\n${target}`;
}

// 订阅身份不含选路代次。换代时统一通知，单图成功或失败只唤醒使用它的组件。
function subscriptionKey(platform: string, target: string, kind: ImageKind) {
  return `${kind}\n${platform}\n${target}`;
}

function emitImage(entry: SignedEntry): void {
  const group = listeners.get(subscriptionKey(entry.platform, entry.target, entry.kind));
  if (group) for (const listener of group) listener();
}

function subscribeStore(key: string, listener: () => void): () => void {
  const group = listeners.get(key) ?? new Set<() => void>();
  group.add(listener);
  listeners.set(key, group);
  ensureSubscribed();
  return () => {
    group.delete(listener);
    if (!group.size) listeners.delete(key);
  };
}

function clearSigned(): void {
  clearTimeout(releaseFrames);
  frames.clear();
  signed.clear();
  urlIndex.clear();
  resignCounts.clear();
}

function runtimeProxied(runtime: RuntimeLike): boolean {
  // 配置读取异常时后端暂停受影响平台：不能当作「总开关关闭」放行原地址。
  return runtime.enabled === true || (runtime.error ?? null) !== null;
}

/**
 * 图片选路指纹：只看配置版本、开关/范围、读取异常、图片项与全局阻断状态。
 * 明确忽略 runtime.revision、active* 连接计数、nextCheckMs、checkedAtMs 等无关变化，
 * 避免一次下载成功/租约变化就清空全部签发地址并反复回源。
 */
export function proxyImageSignature(runtime: RuntimeLike): string {
  const configRevision =
    typeof runtime.configRevision === "number" && Number.isFinite(runtime.configRevision)
      ? runtime.configRevision
      : 0;
  const platforms = Array.isArray(runtime.platforms)
    ? runtime.platforms.filter((item) => typeof item === "string").sort()
    : [];
  const entries = Array.isArray(runtime.entries) ? runtime.entries : [];
  const relevant: string[] = [];
  for (const entry of entries) {
    if (!entry || typeof entry !== "object") continue;
    const platform = typeof entry.platform === "string" ? entry.platform : "";
    const purpose = typeof entry.purpose === "string" ? entry.purpose : "";
    const globalEntry = platform === "" || purpose === "" || purpose === "global" || purpose === "all";
    const imageEntry = purpose === "image";
    const configBlock = entry.state === "config_error" || entry.code === "proxy_config";
    if (!globalEntry && !imageEntry && !configBlock) continue;
    relevant.push(
      [
        platform,
        purpose,
        entry.state ?? "",
        entry.code ?? "",
        imageEntry ? (entry.targetId ?? "") : "",
        imageEntry ? (entry.host ?? "") : "",
        imageEntry ? (entry.port ?? "") : "",
      ].join("|"),
    );
  }
  relevant.sort();
  return JSON.stringify({
    proxied: runtimeProxied(runtime),
    error: runtime.error ?? null,
    configRevision,
    platforms,
    entries: relevant,
  });
}

/** 应用一份 proxy 运行快照；只有图片选路指纹变化才提升签发代次并通知订阅方。 */
function applyRuntime(runtime: RuntimeLike): void {
  const signature = proxyImageSignature(runtime);
  const proxied = runtimeProxied(runtime);
  if (snapshot.known && snapshot.signature === signature) return;
  snapshot = {
    known: true,
    proxied,
    signature,
    generation: snapshot.generation + 1,
  };
  clearSigned();
  inflight.clear();
  for (const notify of snapshotWaiters.splice(0)) notify();
  for (const group of listeners.values()) for (const listener of group) listener();
}

function ensureSubscribed(): void {
  if (subscribed) return;
  subscribed = true;
  installErrorCapture();
  try {
    subscribeProxy((runtime) => applyRuntime(runtime));
  } catch {
    // 订阅失败保持未知：等待超时后返回空串，绝不回退原地址。
  }
}

function waitForKnownSnapshot(timeoutMs: number): Promise<boolean> {
  if (snapshot.known) return Promise.resolve(true);
  if (timeoutMs <= 0) return Promise.resolve(false);
  return new Promise((resolve) => {
    let settled = false;
    const finish = (known: boolean) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolve(known);
    };
    const wake = () => finish(snapshot.known);
    const timer = setTimeout(() => {
      snapshotWaiters = snapshotWaiters.filter((item) => item !== wake);
      finish(false);
    }, timeoutMs);
    snapshotWaiters.push(wake);
  });
}

function withTimeout<T>(promise: Promise<T>, ms: number): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("timeout")), ms);
    promise.then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

function storeSigned(key: string, entry: SignedEntry): void {
  const previous = signed.get(key);
  if (previous) {
    urlIndex.delete(previous.url);
    frames.delete(previous);
  }
  signed.delete(key);
  signed.set(key, entry);
  if (entry.url) urlIndex.set(entry.url, key);
  // 只保留有限条签发地址，超限按写入顺序淘汰最旧项并同步清理索引。
  while (signed.size > MAX_SIGNED_ENTRIES) {
    const oldest = signed.keys().next().value;
    if (oldest === undefined) break;
    const dropped = signed.get(oldest);
    signed.delete(oldest);
    if (dropped) {
      frames.delete(dropped);
      if (urlIndex.get(dropped.url) === oldest) urlIndex.delete(dropped.url);
    }
    resignCounts.delete(oldest);
  }
  while (resignCounts.size > MAX_SIGNED_ENTRIES) {
    const oldest = resignCounts.keys().next().value;
    if (oldest === undefined) break;
    resignCounts.delete(oldest);
  }
}

function enqueueSigned(platform: string, target: string, generation: number, kind: ImageKind): Promise<string> {
  const key = signedKey(platform, target, generation, kind);
  const running = inflight.get(key);
  if (running) return running;
  const promise = new Promise<string>((resolve) => {
    pending.push({ platform, url: target, generation, kind, resolve });
  }).finally(() => {
    if (inflight.get(key) === promise) inflight.delete(key);
  });
  inflight.set(key, promise);
  if (!flushScheduled) {
    flushScheduled = true;
    void Promise.resolve().then(flushPending);
  }
  return promise;
}

async function flushPending(): Promise<void> {
  flushScheduled = false;
  const batch = pending.splice(0, pending.length);
  if (!batch.length) return;
  const generation = snapshot.generation;
  const groups = new Map<ImageKind, PendingItem[]>();
  for (const item of batch) {
    if (!snapshot.known || item.generation !== generation || (item.kind === "original" && !snapshot.proxied)) {
      item.resolve("");
      continue;
    }
    const group = groups.get(item.kind) ?? [];
    group.push(item);
    groups.set(item.kind, group);
  }
  for (const active of groups.values()) {
    for (let offset = 0; offset < active.length; offset += BATCH_SIZE) {
      void requestChunk(active.slice(offset, offset + BATCH_SIZE), generation);
    }
  }
}

async function requestChunk(chunk: PendingItem[], generation: number): Promise<void> {
  let results: Array<string | null> | null = null;
  try {
    const items = chunk.map((item) => [item.platform, item.url]);
    results = await withTimeout(invoke<Array<string | null>>("proxy_images", { items, kind: chunk[0].kind }), INVOKE_TIMEOUT_MS);
  } catch {
    results = null;
  }
  const now = Date.now();
  const current = snapshot.known && snapshot.generation === generation;
  const changed: SignedEntry[] = [];
  if (current) {
    chunk.forEach((item, index) => {
      const value = Array.isArray(results) ? results[index] : null;
      // 只接受后端签发的本机 HTTP 地址；外部数据里的回环地址不会进入这里。
      const valid = typeof value === "string" && value.startsWith("http://127.0.0.1:");
      if (!valid && item.kind === "original") return;
      const key = signedKey(item.platform, item.url, generation, item.kind);
      const entry: SignedEntry = {
        kind: item.kind,
        url: valid ? value : "",
        expiresAt: now + (valid ? SIGNED_TTL_MS : PREVIEW_RETRY_MS),
        platform: item.platform,
        target: item.url,
        generation,
      };
      storeSigned(key, entry);
      changed.push(entry);
    });
  }
  for (const entry of changed) emitImage(entry);
  for (const item of chunk) {
    const entry = signed.get(signedKey(item.platform, item.url, generation, item.kind));
    item.resolve(entry && entry.expiresAt > Date.now() ? entry.url : "");
  }
}

/**
 * 申请平台远端图片的展示地址。失败返回空串；只有快照确定代理关闭时才返回原远端地址。
 */
export async function platformImage(platform: string, url: string, kind: ImageKind = "original"): Promise<string> {
  const name = typeof platform === "string" ? platform.trim() : "";
  const target = typeof url === "string" ? url.trim() : "";
  if (!name || !target) return "";
  ensureSubscribed();
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const known = await waitForKnownSnapshot(attempt === 0 ? FIRST_SNAPSHOT_TIMEOUT_MS : 0);
    if (!known) return "";
    const snap = snapshot;
    if (kind === "original" && !snap.proxied) return target;
    const key = signedKey(name, target, snap.generation, kind);
    const cached = signed.get(key);
    if (cached && cached.expiresAt > Date.now()) return cached.url;
    const result = await enqueueSigned(name, target, snap.generation, kind);
    // 签发期间快照换代：旧结果作废，按新代次重新签发。
    if (snap.generation !== snapshot.generation) continue;
    return result;
  }
  return "";
}

function installErrorCapture(): void {
  if (errorCaptureInstalled || typeof document === "undefined" || typeof document.addEventListener !== "function") {
    return;
  }
  errorCaptureInstalled = true;
  document.addEventListener(
    "error",
    (event) => {
      const element = event.target as { tagName?: string; src?: unknown } | null;
      if (!element || String(element.tagName ?? "").toUpperCase() !== "IMG") return;
      const src = typeof element.src === "string" ? element.src : "";
      const key = src ? urlIndex.get(src) : undefined;
      const entry = key ? signed.get(key) : undefined;
      if (!key || !entry) return;
      // 静态资源失败通常是源站缺图。留空并短暂退避，避免每次滚动都立即回源。
      if (entry.kind !== "original") {
        frames.delete(entry);
        urlIndex.delete(src);
        signed.set(key, { ...entry, url: "", expiresAt: Date.now() + PREVIEW_RETRY_MS });
        emitImage(entry);
        return;
      }
      // 原图回环地址在同一代次内有限次重签。耗尽后保留空项，防止订阅组件立刻再次申请。
      const attempts = resignCounts.get(key) ?? 0;
      signed.delete(key);
      urlIndex.delete(src);
      if (entry.generation !== snapshot.generation || !snapshot.proxied) return;
      if (attempts >= MAX_RESIGN_PER_GENERATION) {
        signed.set(key, { ...entry, url: "", expiresAt: Infinity });
        emitImage(entry);
        return;
      }
      resignCounts.set(key, attempts + 1);
      emitImage(entry);
      void platformImage(entry.platform, entry.target);
    },
    true,
  );
}

// 返回稳定对象，批量签发其他资源时，未变化的组件不会重新渲染。
function selectImage(platform: string, target: string, kind: ImageKind): Snapshot | SignedEntry {
  if (!platform || !target || !snapshot.known) return snapshot;
  const entry = signed.get(signedKey(platform, target, snapshot.generation, kind));
  return entry && entry.expiresAt > Date.now() ? entry : snapshot;
}

// 只复制默认首屏已成功解码的静态图。即使滚动卸载了这些行，返回时也能画出它们。
// 键是签发项本身，换线路、加载失败或重签后都无法复用旧图。不持有 React DOM。
const frames = new Map<SignedEntry, HTMLCanvasElement>();
let framesUntil = 0;
let releaseFrames: ReturnType<typeof setTimeout> | undefined;

export function rememberMonitorImage(img: HTMLImageElement) {
  if (!img.complete || !img.naturalWidth || !img.naturalHeight) return;
  const key = urlIndex.get(img.currentSrc);
  const entry = key && signed.get(key);
  if (!entry || (entry.kind !== "avatar" && entry.kind !== "cover") ||
      frames.has(entry) || entry.expiresAt <= Date.now()) return;
  const canvas = document.createElement("canvas");
  canvas.width = img.naturalWidth;
  canvas.height = img.naturalHeight;
  const ctx = canvas.getContext("2d");
  if (!ctx) return;
  ctx.drawImage(img, 0, 0);
  frames.set(entry, canvas);
  if (frames.size > 48) {
    const oldest = frames.keys().next().value;
    if (oldest) frames.delete(oldest);
  }
}

// 停留在监控页时最多 24 行 × 2 张。离页后与只读预览一起过期。
export function retainMonitorFrames() {
  clearTimeout(releaseFrames);
  if (Date.now() >= framesUntil) frames.clear();
  framesUntil = Infinity;
  return () => {
    framesUntil = Date.now() + 30_000;
    releaseFrames = setTimeout(() => frames.clear(), 30_000);
  };
}

export function monitorFrame(platform: string, url: string, kind: PreviewKind) {
  if (!frames.size || Date.now() >= framesUntil) return;
  const entry = selectImage(platform.trim(), url.trim(), kind);
  return "url" in entry ? frames.get(entry) : undefined;
}

export function useMonitorFrame(platform: string, url: string, kind: PreviewKind) {
  const read = () => monitorFrame(platform, url, kind);
  const subscribe = useCallback((listener: () => void) =>
    subscribeStore(subscriptionKey(platform.trim(), url.trim(), kind), listener), [platform, url, kind]);
  return useSyncExternalStore(subscribe, read, read);
}

/** 仅当前实际挂载的图片续签。多处显示同一资源时，续签也走同一条单飞请求。 */
export function usePlatformImage(platform: string, url: string | null | undefined, kind: ImageKind = "original"): string {
  const name = platform?.trim() ?? "";
  const target = url?.trim() ?? "";
  const read = () => selectImage(name, target, kind);
  const subscribe = useCallback((listener: () => void) =>
    subscribeStore(subscriptionKey(name, target, kind), listener), [name, target, kind]);
  const selected = useSyncExternalStore(subscribe, read, read);
  useEffect(() => {
    if (!name || !target || !snapshot.known || (kind === "original" && !snapshot.proxied)) return;
    if (!("expiresAt" in selected)) {
      void platformImage(name, target, kind);
      return;
    }
    if (!Number.isFinite(selected.expiresAt)) return;
    let renewal = renewals.get(selected);
    if (!renewal) {
      const delay = selected.expiresAt - Date.now() - (selected.url ? REFRESH_LEAD_MS : 0);
      const timer = setTimeout(() => {
        const key = signedKey(name, target, selected.generation, kind);
        if (snapshot.generation !== selected.generation) return;
        // 极长列表滚动时此项可能已经被容量限制淘汰。仍有可见订阅时允许补签。
        const cached = signed.get(key);
        if (cached && cached !== selected) return;
        // 保留仍有效的旧签名，直到同代次新签名返回，避免续签时闪回占位。
        void enqueueSigned(name, target, selected.generation, kind);
      }, Math.max(1000, delay));
      renewal = { timer, count: 0 };
      renewals.set(selected, renewal);
    }
    const shared = renewal;
    shared.count++;
    return () => {
      if (--shared.count === 0) {
        clearTimeout(shared.timer);
        renewals.delete(selected);
      }
    };
  }, [name, target, kind, selected]);
  if (name && snapshot.known && kind === "original" && !snapshot.proxied) return target;
  return "url" in selected ? selected.url : "";
}
