import { roomSetRules } from "../../lib/ipc";
import type { RoomRecord } from "../../lib/bindings/RoomRecord";
import type { RoomRulesInput } from "../../lib/ipc";
import { createRoomRulesQueue } from "./roomRuleInput";

const queue = createRoomRulesQueue((roomId, rules) => roomSetRules(roomId, rules));

/** 对同一房间的备注/标签/规则保存共用串行队列，并发局部补丁互不覆盖。 */
export function patchRoomRules(
  room: RoomRecord,
  patch: Partial<RoomRulesInput>,
): Promise<void> {
  return queue.patch(room, patch);
}

/** 收到新的房间状态时同步队列基线并清理已完成状态。 */
export function observeRoomRules(room: RoomRecord): void {
  queue.observe(room);
}
