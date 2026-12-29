import { useEffect, useState } from "react";
import {
  onProxyChanged,
  proxyRecheck as requestProxyRecheck,
  proxyRuntime as requestProxyRuntime,
  type ProxyEntry,
  type ProxyRuntime,
} from "./ipc";

// ---- 平台与草稿规范化 ----

/** 平台注册表的稳定 ID 与界面展示顺序（后端保存时排序去重，默认全部未勾选）。 */
export const PROXY_PLATFORMS = ["bilibili", "douyu", "huya", "douyin", "soop"] as const;
export type ProxyPlatformId = (typeof PROXY_PLATFORMS)[number];

/** 与后端保存口径一致：去重并按字典序排序。 */
export function normalizeProxyPlatforms(platforms: readonly string[]): string[] {
  return [...new Set(platforms.filter((item) => typeof item === "string" && item.length > 0))].sort();
}

export function toggleProxyPlatform(
  platforms: readonly string[],
  platform: string,
  checked: boolean,
): string[] {
  const next = checked ? [...platforms, platform] : platforms.filter((item) => item !== platform);
  return normalizeProxyPlatforms(next);
}

export function knownProxyPlatforms(platforms: readonly string[]): string[] {
  return normalizeProxyPlatforms(
    platforms.filter((item) => (PROXY_PLATFORMS as readonly string[]).includes(item)),
  );
}

// ---- 地址校验（只做即时提示，后端仍是最终裁决） ----

export type ProxyUrlIssue =
  | "empty"
  | "whitespace"
  | "scheme"
  | "unsupported_scheme"
  | "credentials"
  | "path"
  | "port_missing"
  | "port_invalid"
  | "host_invalid"
  | "invalid";

export type ProxyUrlCheck = { issue: ProxyUrlIssue; blocking: boolean };

/** 主机名标签：禁止下划线、标签首尾连字符与空标签；IDN 先经 URL 规范化为 punycode 再检查。 */
function validProxyHostname(host: string): boolean {
  if (host.length === 0 || host.length > 253) return false;
  if (host.includes("_") || host.includes("\\")) return false;
  if (host.startsWith(".") || host.endsWith(".") || host.includes("..")) return false;
  let asciiHost: string;
  try {
    asciiHost = new URL(`http://${host}:1`).hostname;
  } catch {
    return false;
  }
  // URL 对 IPv6 返回带方括号的 hostname；这里只接受普通域名或 IPv4。
  if (asciiHost.startsWith("[") || asciiHost.length === 0 || asciiHost.length > 253) return false;
  const labels = asciiHost.split(".");
  return labels.every(
    (label) =>
      label.length >= 1 &&
      label.length <= 63 &&
      /^[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?$/.test(label),
  );
}

/**
 * 校验单个代理地址。只接受免认证的 http/https、有效主机、显式 1–65535 端口和可选根路径；
 * 端口前导零按十进制归一（如 080 → 80）。错误只返回原因码，调用方不得回显用户输入的原文
 * （可能包含粘贴进来的凭据）。
 */
export function proxyUrlIssue(raw: string): ProxyUrlIssue | null {
  if (raw.length === 0) return "empty";
  if (raw.length > 2048) return "invalid";
  if (/[\u0000-\u001f\u007f\s]/.test(raw)) return "whitespace";
  // 反斜杠在 URL 解析里可能被当成斜杠，任何位置出现都按无效主机拒绝。
  if (raw.includes("\\")) return "host_invalid";
  const lower = raw.toLowerCase();
  if (lower.startsWith("socks") || lower.startsWith("pac")) return "unsupported_scheme";
  const schemeMatch = /^([a-z][a-z0-9+.-]*):\/\//i.exec(raw);
  if (!schemeMatch) return "scheme";
  const scheme = schemeMatch[1].toLowerCase();
  if (scheme !== "http" && scheme !== "https") return "unsupported_scheme";

  const rest = raw.slice(schemeMatch[0].length);
  const authorityEnd = rest.search(/[/?#]/);
  const authority = authorityEnd === -1 ? rest : rest.slice(0, authorityEnd);
  const tail = authorityEnd === -1 ? "" : rest.slice(authorityEnd);
  if (authority.includes("@")) return "credentials";
  if (authority.length === 0) return "host_invalid";
  // 只允许可选的根路径 "/"；其余路径、查询和片段一律拒绝。
  if (tail.length > 0 && tail !== "/") return "path";

  let portRaw: string;
  if (authority.startsWith("[")) {
    const close = authority.indexOf("]");
    if (close <= 1) return "host_invalid";
    const literal = authority.slice(1, close);
    if (!literal.includes(":") || !/^[0-9A-Fa-f:.]+$/.test(literal)) return "host_invalid";
    const after = authority.slice(close + 1);
    if (after.length === 0) return "port_missing";
    if (!after.startsWith(":")) return "host_invalid";
    portRaw = after.slice(1);
  } else {
    const colon = authority.lastIndexOf(":");
    if (colon === -1) return "port_missing";
    // 未加方括号的 IPv6 会在这里出现多个冒号。
    if (authority.indexOf(":") !== colon) return "host_invalid";
    const host = authority.slice(0, colon);
    portRaw = authority.slice(colon + 1);
    if (!validProxyHostname(host)) return "host_invalid";
  }
  if (portRaw.length === 0) return "port_missing";
  if (!/^\d+$/.test(portRaw)) return "port_invalid";
  const port = Number(portRaw);
  if (!Number.isInteger(port) || port < 1 || port > 65535) return "port_invalid";
  try {
    const parsed = new URL(raw);
    if (!parsed.hostname) return "host_invalid";
  } catch {
    return "host_invalid";
  }
  return null;
}

/**
 * 非空地址一律必须合法：即使总开关关闭，含凭据或其他非法地址也不允许送 IPC/保存；
 * 关闭时只允许清空地址。blocking 保留用于提示层级，目前非法输入全部阻断。
 */
export function checkProxyUrl(enabled: boolean, raw: string): ProxyUrlCheck | null {
  if (raw.length === 0) return enabled ? { issue: "empty", blocking: true } : null;
  const issue = proxyUrlIssue(raw);
  if (!issue) return null;
  return { issue, blocking: true };
}

/**
 * 识别粘贴内容是否携带代理凭据（如 http://user:pass@host:8080 或 user:pass@host:8080）。
 * 普通邮箱地址不拦截；命中时调用方应阻止默认粘贴、不把原文写入草稿或输入框。
 */
export function isCredentialProxyPaste(raw: string): boolean {
  // 任意位置出现带 scheme 且主机段含 @ 的 URL 都按凭据拦截（包括夹在其它文本或多行内容里）。
  if (/[a-z][a-z0-9+.-]*:\/\/[^\s/?#]*@/i.test(raw)) return true;
  for (const line of raw.split(/[\r\n]+/)) {
    const text = line.trim();
    if (!text) continue;
    if (/[\u0000-\u001f\u007f]/.test(text)) continue;
    if (text.includes("\\")) continue;
    const hasScheme = /^[a-z][a-z0-9+.-]*:\/\//i.test(text);
    const withoutScheme = text.replace(/^[a-z][a-z0-9+.-]*:\/\//i, "");
    const authority = withoutScheme.split(/[/?#]/, 1)[0] ?? "";
    if (!authority.includes("@")) continue;
    // 至少有 scheme，或形如 host:port 才视为代理地址；避免把普通邮箱当凭据拦截。
    if (hasScheme || /:\d+$/.test(authority)) return true;
  }
  return false;
}

// ---- 运行快照展示辅助 ----

/** 主机与端口展示；IPv6 字面量补方括号，便于和 host:port 区分。 */
export function formatTargetHostPort(host: string, port: number | null): string {
  const shownHost = host.includes(":") && !host.startsWith("[") ? `[${host}]` : host;
  return port == null ? shownHost : `${shownHost}:${port}`;
}

/** 距下次复核的剩余秒数（向上取整）；已到时间返回 0。只用于前端倒计时，到期判定以后端为准。 */
export function remainingSeconds(nextCheckMs: number | null, nowMs: number): number | null {
  if (nextCheckMs == null || !Number.isFinite(nextCheckMs)) return null;
  return Math.max(0, Math.ceil((nextCheckMs - nowMs) / 1000));
}

/** 本地 24 小时制 HH:mm:ss；用于最近检测与测试时间。 */
export function formatClockTime(ms: number): string {
  const date = new Date(ms);
  const pad = (value: number) => String(value).padStart(2, "0");
  return `${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

export type ProxyPlatformGroup = { platform: string; entries: ProxyEntry[] };

/**
 * 按注册表顺序分组：已勾选但还没有运行项的平台保留空组（界面显示「尚未检测」），
 * 运行项里出现的其他平台排在已注册平台之后。
 */
export function groupProxyEntries(runtime: ProxyRuntime | null): ProxyPlatformGroup[] {
  if (!runtime) return [];
  const map = new Map<string, ProxyEntry[]>();
  for (const platform of runtime.platforms) {
    if (!map.has(platform)) map.set(platform, []);
  }
  for (const entry of runtime.entries) {
    const list = map.get(entry.platform);
    if (list) list.push(entry);
    else map.set(entry.platform, [entry]);
  }
  const rank = (platform: string) => {
    const index = (PROXY_PLATFORMS as readonly string[]).indexOf(platform);
    return index === -1 ? PROXY_PLATFORMS.length : index;
  };
  return [...map.entries()]
    .sort((a, b) => rank(a[0]) - rank(b[0]) || a[0].localeCompare(b[0]))
    .map(([platform, entries]) => ({ platform, entries }));
}

// ---- 运行快照订阅：先订阅事件，再取快照，多次失效只追加一次刷新 ----

type Subscriber = { callback: (snapshot: ProxyRuntime) => void };

let current: ProxyRuntime | null = null;
const subscribers = new Set<Subscriber>();
let stopListening: (() => void) | null = null;
let starting: Promise<void> | null = null;
let reading = false;
let reread = false;
/** 每次显式读取/重检或全部退订都会递增，用来丢弃旧请求的迟到结果。 */
let generation = 0;

/** 最近一次已发布的快照（不触发读取）；供 hook 初始化与多接收方复用。 */
export function getProxySnapshot(): ProxyRuntime | null {
  return current;
}

function publish(next: ProxyRuntime): void {
  // revision 单调递增：晚到的旧快照不能把已发布的新状态拉回去。
  if (
    current &&
    Number.isFinite(next.revision) &&
    Number.isFinite(current.revision) &&
    next.revision < current.revision
  ) {
    return;
  }
  current = next;
  for (const subscriber of [...subscribers]) {
    try {
      subscriber.callback(next);
    } catch {
      // 单个接收方异常不能阻断其他订阅方更新。
    }
  }
}

function requestRefresh(): void {
  if (reading) {
    reread = true;
    return;
  }
  void pump();
}

async function pump(): Promise<void> {
  if (reading) {
    reread = true;
    return;
  }
  reading = true;
  try {
    while (subscribers.size > 0) {
      reread = false;
      const startedAt = generation;
      let snapshot: ProxyRuntime | null = null;
      try {
        snapshot = await requestProxyRuntime();
      } catch {
        // 读取失败保留上一份快照；下一次事件或重新挂载时再试。
        snapshot = null;
      }
      if (startedAt !== generation || subscribers.size === 0) continue;
      if (snapshot) publish(snapshot);
      if (!reread) break;
    }
  } finally {
    reading = false;
  }
}

async function ensureListening(): Promise<void> {
  if (stopListening) return;
  if (starting) return starting;
  starting = (async () => {
    try {
      const off = await onProxyChanged(() => {
        requestRefresh();
      });
      // 订阅完成前所有接收方都已离开：立即退订，避免泄漏监听。
      if (subscribers.size === 0) off();
      else stopListening = off;
    } catch {
      // 无 Tauri 运行时（浏览器预览）或事件不可用时，仍允许挂载时读取一次快照。
    } finally {
      starting = null;
    }
  })();
  return starting;
}

/** 订阅运行快照：先注册 proxy://changed 监听，再取完整快照；多接收方共用一次事件订阅。 */
export function subscribeProxy(callback: (snapshot: ProxyRuntime) => void): () => void {
  const subscriber: Subscriber = { callback };
  subscribers.add(subscriber);
  // 监听已经就绪时，新接收方立即拿到缓存快照；监听尚未建立时等订阅完成后再交付快照。
  let delivered = false;
  const deliverCached = () => {
    if (delivered || !current) return;
    delivered = true;
    try {
      callback(current);
    } catch {
      // 隔离接收方异常；刷新仍会继续。
    }
  };
  if (stopListening) deliverCached();
  void (async () => {
    await ensureListening();
    if (!subscribers.has(subscriber)) return;
    deliverCached();
    // 已有快照时刷新一次拿最新状态；首次读取尚未完成时复用同一轮结果，避免同时挂载触发重复读取。
    if (current !== null || !reading) requestRefresh();
  })();
  return () => {
    if (!subscribers.delete(subscriber)) return;
    if (subscribers.size === 0) {
      generation += 1;
      reread = false;
      const off = stopListening;
      stopListening = null;
      off?.();
    }
  };
}

async function fetchAndPublish(): Promise<ProxyRuntime> {
  generation += 1;
  const snapshot = await requestProxyRuntime();
  publish(snapshot);
  return snapshot;
}

/** 读取当前生效的代理运行快照，并同步给所有订阅方。 */
export function proxyRuntime(): Promise<ProxyRuntime> {
  return fetchAndPublish();
}

/** 主动重读运行快照（刷新状态）；与 proxyRuntime 相同，单独命名以表达界面意图。 */
export function refreshProxyRuntime(): Promise<ProxyRuntime> {
  return fetchAndPublish();
}

/** 仅复验当前生效配置或后端登记的目标；结果直接发布为最新快照。 */
export async function proxyRecheck(platform?: string, targetId?: string): Promise<ProxyRuntime> {
  generation += 1;
  const snapshot = await requestProxyRecheck(platform, targetId);
  publish(snapshot);
  return snapshot;
}

/** 组件挂载即订阅运行快照；卸载自动退订，运行状态不参与设置脏检查。 */
export function useProxyRuntime(): ProxyRuntime | null {
  const [runtime, setRuntime] = useState<ProxyRuntime | null>(() => current);
  useEffect(() => subscribeProxy(setRuntime), []);
  return runtime;
}
