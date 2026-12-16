/**
 * 实时表情加载失败的有界冷却缓存：
 * - 冷却期内直接走文字占位，避免表情 CDN 短暂故障时每条弹幕都重复请求；
 * - 冷却期（TTL）过后自动允许重试，CDN 恢复后无需重启即可自愈；
 * - 容量达到上限时淘汰最早写入的条目，避免失败集合无限增长。
 */
export const EMOTE_FAILURE_TTL_MS = 30_000;
export const MAX_FAILED_EMOTES = 512;

export type EmoteFailureCache = {
  isCoolingDown: (url: string, now?: number) => boolean;
  markFailed: (url: string, now?: number) => void;
  clear: () => void;
  readonly size: number;
};

export function createEmoteFailureCache(options?: {
  ttlMs?: number;
  maxEntries?: number;
  now?: () => number;
}): EmoteFailureCache {
  const ttlMs = options?.ttlMs ?? EMOTE_FAILURE_TTL_MS;
  const maxEntries = Math.max(1, options?.maxEntries ?? MAX_FAILED_EMOTES);
  const nowOf = options?.now ?? (() => Date.now());
  const failures = new Map<string, number>();

  const isCoolingDown = (url: string, now = nowOf()): boolean => {
    const failedAt = failures.get(url);
    if (failedAt === undefined) return false;
    if (now - failedAt >= ttlMs) {
      failures.delete(url);
      return false;
    }
    return true;
  };

  const markFailed = (url: string, now = nowOf()): void => {
    // 重新置入 Map 尾部，使其成为最新写入；超限时队首即最早写入项。
    failures.delete(url);
    failures.set(url, now);
    while (failures.size > maxEntries) {
      const oldest = failures.keys().next().value;
      if (oldest === undefined) break;
      failures.delete(oldest);
    }
  };

  return {
    isCoolingDown,
    markFailed,
    clear: () => failures.clear(),
    get size() {
      return failures.size;
    },
  };
}
