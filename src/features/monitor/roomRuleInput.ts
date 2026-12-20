import type { RoomRecord } from "../../lib/bindings/RoomRecord";
import type { RoomRulesInput } from "../../lib/ipc";

export function parseTags(tags: string): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const raw of tags.split(/[,，]/)) {
    const tag = raw.trim();
    if (!tag) continue;
    const key = tag.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(tag);
  }
  return out;
}

/** 标题关键词与标签一样按中英文逗号拆分，去首尾空白、空项与重复词。 */
export function parseTitleKeywords(raw: string): string[] {
  return parseTags(raw);
}

export type GlobalSplitDefaults = {
  splitMaxDurationSec: number;
  splitMaxSizeMb: number;
};

export type EffectiveRoomSplit = {
  /** 实际生效的时长上限（秒）；0 表示不按时长分割。 */
  durationSec: number;
  /** 实际生效的大小上限（MB）；0 表示不按大小分割。 */
  sizeMb: number;
  /** 房间明确填写了覆盖值（包括 0）；false 表示跟随全局。 */
  durationOverridden: boolean;
  sizeOverridden: boolean;
  /** 启用时长或大小分割的录像只支持手动合并，不进入自动无损合并。 */
  blocksAutoMerge: boolean;
};

function nonNegativeSplitValue(value: number | null | undefined): number | null {
  if (typeof value !== "number" || !Number.isFinite(value)) return null;
  return Math.max(0, Math.round(value));
}

/**
 * 按开录设置相同的规则解析房间实际生效的时长/大小分割：
 * 房间 null 跟随全局，房间 0 明确关闭；任一项大于 0 都会阻止自动无损合并。
 */
export function resolveEffectiveRoomSplit(
  room: { splitMaxDurationSec: number | null; splitMaxSizeMb: number | null },
  globalSplit: GlobalSplitDefaults | null | undefined,
): EffectiveRoomSplit {
  const roomDuration = nonNegativeSplitValue(room.splitMaxDurationSec);
  const roomSize = nonNegativeSplitValue(room.splitMaxSizeMb);
  const globalDuration = nonNegativeSplitValue(globalSplit?.splitMaxDurationSec) ?? 0;
  const globalSize = nonNegativeSplitValue(globalSplit?.splitMaxSizeMb) ?? 0;
  const durationSec = roomDuration ?? globalDuration;
  const sizeMb = roomSize ?? globalSize;
  return {
    durationSec,
    sizeMb,
    durationOverridden: roomDuration !== null,
    sizeOverridden: roomSize !== null,
    blocksAutoMerge: durationSec > 0 || sizeMb > 0,
  };
}

/** 只有有效排除词时才需要在规则编辑区提示无标题误录后的自动清理。 */
export function isExcludeOnlyTitleRules(input: {
  titleInclude?: string | null;
  titleExclude?: string | null;
}): boolean {
  return (
    parseTitleKeywords(input.titleInclude ?? "").length === 0 &&
    parseTitleKeywords(input.titleExclude ?? "").length > 0
  );
}

/** InlineTags 的 Escape 决策：TagInput 已消费（取消高亮）时保持编辑，否则取消编辑且不保存。 */
export function resolveInlineTagsEscape(key: string, defaultPrevented: boolean): "ignore" | "cancel-edit" {
  if (key !== "Escape" || defaultPrevented) return "ignore";
  return "cancel-edit";
}

/** 单个直播间最多 3 个标签；展示与内联创建共用。 */
export const MAX_ROOM_TAGS = 3;

/** 把房间当前规则拼成保存载荷；内联备注/标签只覆盖自己的字段，其余保持原值。 */
export function toRulesInput(
  room: RoomRecord,
  patch: Partial<RoomRulesInput> = {},
): RoomRulesInput {
  return {
    note: room.note,
    tags: room.tags,
    titleInclude: room.titleInclude,
    titleExclude: room.titleExclude,
    splitMaxDurationSec: room.splitMaxDurationSec,
    splitMaxSizeMb: room.splitMaxSizeMb,
    notifyLive: room.notifyLive,
    notifyError: room.notifyError,
    ...patch,
  };
}

export const ROOM_RULE_KEYS: readonly (keyof RoomRulesInput)[] = [
  "note",
  "tags",
  "titleInclude",
  "titleExclude",
  "splitMaxDurationSec",
  "splitMaxSizeMb",
  "notifyLive",
  "notifyError",
];

function roomRulesEqual(a: RoomRulesInput, b: RoomRulesInput): boolean {
  return ROOM_RULE_KEYS.every((key) => a[key] === b[key]);
}

/** 只挑出相对基线真正发生变化的字段，供规则抽屉局部保存，避免把旧值覆盖回其他并发编辑。 */
export function diffRoomRules(base: RoomRulesInput, next: RoomRulesInput): Partial<RoomRulesInput> {
  const patch: Partial<RoomRulesInput> = {};
  for (const key of ROOM_RULE_KEYS) {
    if (base[key] !== next[key]) {
      (patch as Record<string, unknown>)[key] = next[key];
    }
  }
  return patch;
}

export type RoomRulesSender = (roomId: string, rules: RoomRulesInput) => Promise<void>;

type RoomRuleOp = {
  patch: Partial<RoomRulesInput>;
  keys: (keyof RoomRulesInput)[];
  resolve: () => void;
  reject: (reason: unknown) => void;
};

type RoomRuleState = {
  /** 最新已确认/排队生效的规则基线，用于合并同一房间的后续局部补丁。 */
  base: RoomRulesInput;
  /** 上一次从 React props 观察到的房间规则快照，用来识别真正的外部更新。 */
  lastIncoming: RoomRulesInput;
  queue: RoomRuleOp[];
  running: boolean;
  pendingKeys: Map<keyof RoomRulesInput, number>;
};

export type RoomRulesQueue = {
  /** 按房间串行提交局部补丁；同一房间快速连续保存时，后续请求会基于最新基线合并。 */
  patch: (room: RoomRecord, patch: Partial<RoomRulesInput>) => Promise<void>;
  /** 收到最新房间状态时同步队列基线，并在无排队时清理已完成房间的状态。 */
  observe: (room: RoomRecord) => void;
  /** 当前仍有排队/进行中写入的房间数量（供测试与诊断使用）。 */
  pendingRooms: () => number;
};

/**
 * 按 roomId 串行化 `roomSetRules` 写入的队列：
 * - 外部传入的 React `room` props 可能滞后于刚发出的写入；只有 props 中真正变化的字段才更新基线，
 *   并跳过仍有补丁在途/排队的字段，避免旧 props 覆盖掉刚保存的备注或标签；
 * - 每个补丁执行时才基于当前基线合并，前一个写入失败只回滚该次写入，不会毒化后续排队；
 * - 队列排空且基线已追上最新房间状态，或收到最新房间状态后清理该房间的内存状态。
 */
export function createRoomRulesQueue(send: RoomRulesSender): RoomRulesQueue {
  const states = new Map<string, RoomRuleState>();

  const applyIncoming = (state: RoomRuleState, incoming: RoomRulesInput) => {
    const merged: RoomRulesInput = { ...state.base };
    let changed = false;
    for (const key of ROOM_RULE_KEYS) {
      if (incoming[key] === state.lastIncoming[key]) continue;
      if ((state.pendingKeys.get(key) ?? 0) > 0) continue;
      if (merged[key] !== incoming[key]) {
        (merged as Record<string, unknown>)[key] = incoming[key];
        changed = true;
      }
    }
    if (changed) state.base = merged;
    state.lastIncoming = incoming;
  };

  const maybeCleanup = (roomId: string, state: RoomRuleState) => {
    if (state.running || state.queue.length > 0) return;
    if (roomRulesEqual(state.base, state.lastIncoming)) {
      states.delete(roomId);
    }
  };

  const settleKeys = (state: RoomRuleState, keys: (keyof RoomRulesInput)[]) => {
    for (const key of keys) {
      const count = (state.pendingKeys.get(key) ?? 0) - 1;
      if (count > 0) state.pendingKeys.set(key, count);
      else state.pendingKeys.delete(key);
    }
  };

  const drain = async (roomId: string, state: RoomRuleState) => {
    if (state.running) return;
    state.running = true;
    try {
      while (state.queue.length > 0) {
        const op = state.queue.shift();
        if (!op) break;
        const next: RoomRulesInput = { ...state.base, ...op.patch };
        try {
          await send(roomId, next);
          state.base = next;
          settleKeys(state, op.keys);
          op.resolve();
        } catch (err) {
          settleKeys(state, op.keys);
          op.reject(err);
        }
      }
    } finally {
      state.running = false;
      maybeCleanup(roomId, state);
    }
  };

  return {
    patch(room, patch) {
      const roomId = room.id;
      const incoming = toRulesInput(room);
      let state = states.get(roomId);
      if (!state) {
        state = {
          base: incoming,
          lastIncoming: incoming,
          queue: [],
          running: false,
          pendingKeys: new Map(),
        };
        states.set(roomId, state);
      } else {
        applyIncoming(state, incoming);
      }
      const keys = ROOM_RULE_KEYS.filter((key) => patch[key] !== undefined);
      return new Promise<void>((resolve, reject) => {
        for (const key of keys) {
          state!.pendingKeys.set(key, (state!.pendingKeys.get(key) ?? 0) + 1);
        }
        state!.queue.push({ patch, keys, resolve, reject });
        void drain(roomId, state!);
      });
    },
    observe(room) {
      const state = states.get(room.id);
      if (!state) return;
      applyIncoming(state, toRulesInput(room));
      maybeCleanup(room.id, state);
    },
    pendingRooms() {
      return states.size;
    },
  };
}
