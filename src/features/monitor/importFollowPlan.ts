import type { DouyinFollow } from "../../lib/bindings/DouyinFollow";
import type { FollowingUser } from "../../lib/bindings/FollowingUser";
import type { ImportRoomInput } from "../../lib/bindings/ImportRoomInput";
import type { LiveStatus } from "../../lib/bindings/LiveStatus";

export type FollowRoomRef = {
  id?: string;
  roomKey: string;
  platformUid: string | null;
  internalRoomId: string | null;
  batchFollow?: boolean;
};

export type DouyinImportChosen = {
  user: Pick<FollowingUser, "uid" | "uname"> & { avatarUrl?: string | null };
  status?: LiveStatus;
  meta?: DouyinFollow;
};

function text(value: string | null | undefined): string {
  return typeof value === "string" ? value.trim() : "";
}

/**
 * 判断一条抖音关注是否对应监控列表里已经存在的房间。
 * 兼容手动添加的离线房间（可能只带 web_rid、内部 room_id 或 platform_uid 之一）。
 */
export function matchDouyinRoom(
  rooms: readonly FollowRoomRef[],
  chosen: DouyinImportChosen,
): FollowRoomRef | null {
  const meta = chosen.meta;
  const status = chosen.status;
  const uids = new Set([text(chosen.user.uid), text(meta?.uid)].filter(Boolean));
  const webRids = new Set([text(meta?.webRid), text(status?.roomId)].filter(Boolean));
  const internalIds = new Set([text(meta?.internalRoomId), text(status?.shortId)].filter(Boolean));
  const promoted = text(meta?.promotedRoomId);
  for (const room of rooms) {
    if (promoted && room.id && room.id === promoted) return room;
    if (room.platformUid && uids.has(room.platformUid.trim())) return room;
    const key = room.roomKey.trim();
    if (key && (webRids.has(key) || internalIds.has(key))) return room;
    const internal = room.internalRoomId?.trim() ?? "";
    if (internal && (internalIds.has(internal) || webRids.has(internal))) return room;
  }
  return null;
}

/**
 * 抖音导入计划：
 * - 在播且有 web_rid、以及与现有手动房匹配的条目一律走 `roomsImport`（补齐 platform_uid/batch_follow）；
 * - 只有尚未建房、且不在播/没有 web_rid 的关注才进入 `douyin_pool_add` 关注池；
 * - 已添加的离线房绝不会再被丢进关注池造成双重标签与无限重复勾选。
 */
export function planDouyinImport(
  rooms: readonly FollowRoomRef[],
  chosen: readonly DouyinImportChosen[],
): { roomInputs: ImportRoomInput[]; pending: DouyinFollow[] } {
  const roomInputs: ImportRoomInput[] = [];
  const pending: DouyinFollow[] = [];
  for (const item of chosen) {
    const meta = item.meta;
    if (!meta) continue;
    const matched = matchDouyinRoom(rooms, item);
    const webRid = text(meta.webRid) || text(item.status?.roomId);
    const liveReady = Boolean(meta.isLive && webRid);
    if (!matched && !liveReady) {
      pending.push(meta);
      continue;
    }
    const roomId = text(matched?.roomKey) || webRid;
    if (!roomId) continue;
    const internalRoomId =
      text(meta.internalRoomId) ||
      text(item.status?.shortId) ||
      text(matched?.internalRoomId) ||
      null;
    roomInputs.push({
      platform: "douyin",
      uid: text(item.user.uid) || text(meta.uid),
      roomId,
      shortId: text(meta.webRid) || text(matched?.roomKey) || null,
      internalRoomId,
      uname: meta.uname || item.user.uname,
      title: meta.title,
      avatarUrl: meta.avatarUrl ?? item.user.avatarUrl ?? null,
      coverUrl: meta.coverUrl,
      areaName: meta.areaName,
      isLive: meta.isLive,
      startedAt: meta.startedAt,
      startedAtSource: meta.startedAtSource ?? null,
      online: meta.online,
      videoLoop: false,
    });
  }
  return { roomInputs, pending };
}
