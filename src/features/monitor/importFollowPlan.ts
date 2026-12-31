import type { DouyinFollow } from "../../lib/bindings/DouyinFollow";
import type { FollowingUser } from "../../lib/bindings/FollowingUser";
import type { ImportRoomInput } from "../../lib/bindings/ImportRoomInput";
import type { LiveStatus } from "../../lib/bindings/LiveStatus";

export type FollowRoomRef = {
  platform?: string;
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
 * 一批只建立一次索引。仅匹配抖音房间，UID 和房号分开，多个别名命中时沿用列表中最先匹配的房间。
 */
function indexDouyinRooms(rooms: readonly FollowRoomRef[]) {
  const ids = new Map<string, number>();
  const uids = new Map<string, number>();
  const roomNumbers = new Map<string, number>();
  // 反向填充，重复标识最后保留最小下标。
  for (let i = rooms.length - 1; i >= 0; i--) {
    const room = rooms[i];
    if (room.platform != null && room.platform !== "douyin") continue;
    if (room.id) ids.set(room.id, i);
    if (room.platformUid) uids.set(room.platformUid.trim(), i);
    roomNumbers.set(room.roomKey.trim(), i);
    if (room.internalRoomId) roomNumbers.set(room.internalRoomId.trim(), i);
  }
  const find = (index: Map<string, number>, key?: string | null) =>
    index.get(text(key)) ?? rooms.length;
  uids.delete("");
  roomNumbers.delete("");
  return ({ user, meta, status }: DouyinImportChosen) => rooms[Math.min(
    find(ids, meta?.promotedRoomId), find(uids, user.uid), find(uids, meta?.uid),
    find(roomNumbers, meta?.webRid), find(roomNumbers, status?.roomId),
    find(roomNumbers, meta?.internalRoomId), find(roomNumbers, status?.shortId),
  )];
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
  const match = indexDouyinRooms(rooms);
  for (const item of chosen) {
    const meta = item.meta;
    if (!meta) continue;
    const matched = match(item);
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
