import type { DouyinFollow } from "../../lib/ipc";

function hasText(value: string | null | undefined): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

/**
 * 合并同一 uid 的关注项。
 *
 * 首屏在播流（`douyin_live_follows`）带有完整 webRid/标题/人气，而后台翻页的
 * `following/list` 可能给的是离线或缺少 webRid 的残缺项。此时必须保留在播流的
 * 完整直播信息，只用翻页项补齐身份字段并同步关注池标记，避免列表闪烁或丢 webRid。
 * 反过来，如果翻页项本身带有更完整的在播信息（isLive 且 webRid），则以它为主。
 */
export function mergeDouyinFollow(
  existing: DouyinFollow | undefined,
  incoming: DouyinFollow,
): DouyinFollow {
  if (!existing) return { ...incoming };

  const existingLive = existing.isLive && hasText(existing.webRid);
  const incomingLive = incoming.isLive && hasText(incoming.webRid);

  if (existingLive && !incomingLive) {
    return {
      ...existing,
      secUid: hasText(existing.secUid) ? existing.secUid : incoming.secUid,
      avatarUrl: hasText(existing.avatarUrl) ? existing.avatarUrl : incoming.avatarUrl,
      uname: hasText(existing.uname) ? existing.uname : incoming.uname,
      inPool: incoming.inPool,
      promotedRoomId: incoming.promotedRoomId,
    };
  }

  if (incomingLive) {
    // 不把上次直播的标题和时间带进另一间房或新场。时间与来源必须成对保留。
    const sameRoom = existingLive && existing.webRid === incoming.webRid &&
      !(existing.internalRoomId && incoming.internalRoomId && existing.internalRoomId !== incoming.internalRoomId);
    const laterStart = existing.startedAtSource === "start_time" && incoming.startedAtSource === "start_time" &&
      existing.startedAt != null && incoming.startedAt != null && incoming.startedAt > existing.startedAt;
    const sameScene = sameRoom && !laterStart;
    const keepStart = sameScene && (incoming.startedAt == null ||
      (existing.startedAtSource === "start_time" && incoming.startedAtSource !== "start_time"));
    return {
      ...existing,
      ...incoming,
      secUid: hasText(incoming.secUid) ? incoming.secUid : existing.secUid,
      avatarUrl: hasText(incoming.avatarUrl) ? incoming.avatarUrl : existing.avatarUrl,
      uname: hasText(incoming.uname) ? incoming.uname : existing.uname,
      internalRoomId: incoming.internalRoomId ?? existing.internalRoomId,
      title: hasText(incoming.title) ? incoming.title : sameScene ? existing.title : "",
      coverUrl: hasText(incoming.coverUrl) ? incoming.coverUrl : sameScene ? existing.coverUrl : null,
      online: incoming.online ?? existing.online,
      startedAt: keepStart ? existing.startedAt : incoming.startedAt,
      startedAtSource: keepStart ? existing.startedAtSource : incoming.startedAtSource,
      inPool: incoming.inPool,
      promotedRoomId: incoming.promotedRoomId,
    };
  }

  return {
    ...incoming,
    secUid: hasText(incoming.secUid) ? incoming.secUid : existing.secUid,
    avatarUrl: hasText(incoming.avatarUrl) ? incoming.avatarUrl : existing.avatarUrl,
    uname: hasText(incoming.uname) ? incoming.uname : existing.uname,
    webRid: incoming.webRid ?? existing.webRid,
    internalRoomId: incoming.internalRoomId ?? existing.internalRoomId,
    title: hasText(incoming.title) ? incoming.title : existing.title,
    coverUrl: incoming.isLive ? incoming.coverUrl : incoming.coverUrl ?? existing.coverUrl,
    areaName: incoming.areaName ?? existing.areaName,
    online: incoming.online ?? existing.online,
    startedAt: incoming.startedAt ?? existing.startedAt,
    startedAtSource: incoming.startedAt == null ? existing.startedAtSource : incoming.startedAtSource,
    inPool: incoming.inPool,
    promotedRoomId: incoming.promotedRoomId,
  };
}

/**
 * 是否允许点击导入。
 *
 * 抖音首屏在播流到达后即可导入。SOOP 返回不完整但有效的预览批次时也允许导入，
 * 请求失败或正在重试时不能提交上一次的名单。导入进行中一律禁止重复触发。
 */
export function canTriggerFollowImport(params: {
  phase: string;
  source: string;
  userCount: number;
  importing: boolean;
}): boolean {
  if (params.importing) return false;
  if (params.phase === "ready") return true;
  if (params.source === "soop") return params.phase === "partial" && params.userCount > 0;
  return params.source === "douyin" && params.phase === "follows" && params.userCount > 0;
}
