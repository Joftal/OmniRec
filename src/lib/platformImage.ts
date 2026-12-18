import { useEffect, useSyncExternalStore } from "react";
import { invoke } from "./invoke";
import { subscribeProxy } from "./proxy";

/**
 * 远端图片统一入口：
 * - 代理关闭且快照已知：返回原远端地址，保留 WebView 原加载行为；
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

type SignedEntry = {
  url: string;
  expiresAt: number;
  platform: string;
  target: string;
  generation: number;
};

type PendingItem = {
  platform: string;
  url: string;
  generation: number;
  resolve: (value: string) => void;
};

const UNKNOWN: Snapshot = { known: false, proxied: true, signature: "", generation: 0 };
let snapshot: Snapshot = UNKNOWN;
let storeVersion = 0;
const signed = new Map<string, SignedEntry>();
/** 回环签发地址 → 缓存键，用于捕获图片加载失败（410 过期/版本失效）后重签。 */
const urlIndex = new Map<string, string>();
const resignCounts = new Map<string, number>();
const inflight = new Map<string, Promise<string>>();
const pending: PendingItem[] = [];
let flushScheduled = false;
let subscribed = false;
let snapshotWaiters: Array<() => void> = [];
const listeners = new Set<() => void>();
let errorCaptureInstalled = false;

function signedKey(platform: string, target: string, generation: number): string {
  return `${generation}\n${platform}\n${target}`;
}

function emit(): void {
  storeVersion += 1;
  for (const listener of listeners) listener();
}

function subscribeStore(listener: () => void): () => void {
  listeners.add(listener);
  ensureSubscribed();
  return () => {
    listeners.delete(listener);
  };
}

function getVersion(): number {
  return storeVersion;
}

function clearSigned(): void {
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
  emit();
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
  if (previous) urlIndex.delete(previous.url);
  signed.delete(key);
  signed.set(key, entry);
  urlIndex.set(entry.url, key);
  // 只保留有限条签发地址，超限按写入顺序淘汰最旧项并同步清理索引。
  while (signed.size > MAX_SIGNED_ENTRIES) {
    const oldest = signed.keys().next().value;
    if (oldest === undefined) break;
    const dropped = signed.get(oldest);
    signed.delete(oldest);
    if (dropped && urlIndex.get(dropped.url) === oldest) urlIndex.delete(dropped.url);
    resignCounts.delete(oldest);
  }
  while (resignCounts.size > MAX_SIGNED_ENTRIES) {
    const oldest = resignCounts.keys().next().value;
    if (oldest === undefined) break;
    resignCounts.delete(oldest);
  }
}

function enqueueSigned(platform: string, target: string, generation: number): Promise<string> {
  const key = signedKey(platform, target, generation);
  const running = inflight.get(key);
  if (running) return running;
  const promise = new Promise<string>((resolve) => {
    pending.push({ platform, url: target, generation, resolve });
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
  const current = snapshot.known && snapshot.proxied;
  const active: PendingItem[] = [];
  for (const item of batch) {
    if (current && item.generation === generation) {
      active.push(item);
    } else {
      item.resolve("");
    }
  }
  for (let offset = 0; offset < active.length; offset += BATCH_SIZE) {
    void requestChunk(active.slice(offset, offset + BATCH_SIZE), generation);
  }
}

async function requestChunk(chunk: PendingItem[], generation: number): Promise<void> {
  let results: Array<string | null> | null = null;
  try {
    const items = chunk.map((item) => [item.platform, item.url]);
    results = await withTimeout(invoke<Array<string | null>>("proxy_images", { items }), INVOKE_TIMEOUT_MS);
  } catch {
    results = null;
  }
  const now = Date.now();
  const current = snapshot.known && snapshot.proxied && snapshot.generation === generation;
  let changed = false;
  if (current && Array.isArray(results)) {
    results.forEach((value, index) => {
      const item = chunk[index];
      // 只接受后端签发的本机 HTTP 地址；外部数据里的回环地址不会进入这里。
      if (!item || typeof value !== "string" || !value.startsWith("http://127.0.0.1:")) return;
      const key = signedKey(item.platform, item.url, generation);
      storeSigned(key, {
        url: value,
        expiresAt: now + SIGNED_TTL_MS,
        platform: item.platform,
        target: item.url,
        generation,
      });
      changed = true;
    });
  }
  // 同一批渲染请求合并为一次通知。
  if (changed) emit();
  for (const item of chunk) {
    const entry = signed.get(signedKey(item.platform, item.url, generation));
    item.resolve(entry && entry.expiresAt > Date.now() ? entry.url : "");
  }
}

/**
 * 申请平台远端图片的展示地址。失败返回空串；只有快照确定代理关闭时才返回原远端地址。
 */
export async function platformImage(platform: string, url: string): Promise<string> {
  const name = typeof platform === "string" ? platform.trim() : "";
  const target = typeof url === "string" ? url.trim() : "";
  if (!name || !target) return "";
  ensureSubscribed();
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const known = await waitForKnownSnapshot(attempt === 0 ? FIRST_SNAPSHOT_TIMEOUT_MS : 0);
    if (!known) return "";
    const snap = snapshot;
    if (!snap.proxied) return target;
    const key = signedKey(name, target, snap.generation);
    const cached = signed.get(key);
    if (cached && cached.expiresAt > Date.now()) return cached.url;
    const result = await enqueueSigned(name, target, snap.generation);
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
      // 回环地址失效（410）时只在同一代次内有限次重签；耗尽后清空展示占位，绝不回填原地址。
      const attempts = resignCounts.get(key) ?? 0;
      signed.delete(key);
      urlIndex.delete(src);
      if (entry.generation !== snapshot.generation || !snapshot.proxied || attempts >= MAX_RESIGN_PER_GENERATION) {
        emit();
        return;
      }
      resignCounts.set(key, attempts + 1);
      emit();
      void platformImage(entry.platform, entry.target);
    },
    true,
  );
}

function generationToken(): string {
  if (!snapshot.known) return "unknown";
  return `${snapshot.generation}:${snapshot.proxied ? "1" : "0"}`;
}

function selectImage(platform: string, target: string): string {
  if (!platform || !target || !snapshot.known) return "";
  if (!snapshot.proxied) return target;
  const entry = signed.get(signedKey(platform, target, snapshot.generation));
  return entry && entry.expiresAt > Date.now() ? entry.url : "";
}

/**
 * 组件用图片地址：未知/等待/失败返回空串占位；代理关闭返回原远端；代理开启返回本机签发地址，
 * 并在到期前或加载失败后重签。外部传入的空值直接返回空串。
 */
export function usePlatformImage(platform: string, url: string | null | undefined): string {
  const name = typeof platform === "string" ? platform.trim() : "";
  const target = typeof url === "string" ? url.trim() : "";
  useSyncExternalStore(subscribeStore, getVersion, getVersion);
  const token = generationToken();
  const value = selectImage(name, target);
  useEffect(() => {
    if (!name || !target) return;
    ensureSubscribed();
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;

    const schedule = (generation: number, delayMs: number) => {
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => {
        timer = undefined;
        if (cancelled) return;
        const snap = snapshot;
        if (!snap.known || !snap.proxied || snap.generation !== generation) return;
        const key = signedKey(name, target, generation);
        const entry = signed.get(key);
        if (entry) urlIndex.delete(entry.url);
        signed.delete(key);
        void load();
      }, Math.max(1000, delayMs));
    };

    const load = async () => {
      if (cancelled) return;
      const before = snapshot;
      const signedUrl = await platformImage(name, target);
      if (cancelled) return;
      const after = snapshot;
      if (!after.known || !after.proxied || after.generation !== before.generation) return;
      const entry = signed.get(signedKey(name, target, after.generation));
      if (signedUrl && entry) {
        const delay = entry.expiresAt - Date.now() - REFRESH_LEAD_MS;
        schedule(after.generation, delay > 0 ? delay : SIGNED_TTL_MS / 2);
      }
    };

    void load();
    return () => {
      cancelled = true;
      if (timer) clearTimeout(timer);
    };
  }, [name, target, token]);
  return value;
}
