import type { RoomView } from "../../lib/bindings/RoomView";
import { parseTags } from "./roomRuleInput.ts";
import { confirmedRoomTitle } from "./roomTitleState.ts";

type Criteria = {
  platform: string;
  tag: string;
  query: string;
  onlyRecording: boolean;
  sort: { key: "live" | "record"; dir: "asc" | "desc" } | null;
  collator: Intl.Collator;
  platformText: (key: string) => string;
};

export type RoomListIndex = {
  views: RoomView[];
  criteria: Criteria;
  keys: string[];
  byName: number[];
  shown: number[];
  counts: Record<string, number>;
  recordingCount: number;
  tagOptions: { value: string; label: string; count: number }[];
};

export const PREVIEW_ROWS = 24;

// 切页时只保留默认排序的首屏预览。绝不把旧房态作为录制、跳转或订阅的输入。
export class MonitorPreviewCache {
  private value?: {
    rows: RoomView[];
    total: number;
    recording: number;
    locale: string;
    expires: number;
  };

  remember(
    index: RoomListIndex,
    locale: string,
    hasFrame?: (platform: string, url: string, kind: "avatar" | "cover") => boolean,
  ) {
    this.value = {
      rows: index.byName.slice(0, PREVIEW_ROWS).map(i => {
        const view = index.views[i];
        // 只保留有本地画面的查找键。过渡列表只读这些像素，不为已移除的房间回源。
        const { platform, avatarUrl, coverUrl } = view.room;
        return { ...view, room: {
          ...view.room,
          avatarUrl: avatarUrl && hasFrame?.(platform, avatarUrl, "avatar") ? avatarUrl : null,
          coverUrl: coverUrl && hasFrame?.(platform, coverUrl, "cover") ? coverUrl : null,
        } };
      }),
      total: index.views.length,
      recording: index.recordingCount,
      locale,
      expires: Date.now() + 30_000,
    };
  }

  read(locale: string) {
    const value = this.value;
    return value && value.locale === locale && value.rows.length && Date.now() < value.expires
      ? value : undefined;
  }
}

function label(view: RoomView) {
  return view.room.hostName || confirmedRoomTitle(view) || view.room.roomKey;
}

/** 结果只保存位置。无关的房态更新复用排序和标签统计，行内容始终从当前快照读取。 */
export function roomListIndex(views: RoomView[], criteria: Criteria, prev?: RoomListIndex): RoomListIndex {
  const { platform, tag, query, onlyRecording, sort, collator, platformText } = criteria;
  const needle = query.trim().toLowerCase();
  const old = prev?.criteria;
  let membership = !prev || prev.views.length !== views.length;
  let tags = old?.collator !== collator;
  let namesChanged = tags;
  let reorder = !old || tags || old.query !== query || old.tag !== tag || old.platform !== platform ||
    old.onlyRecording !== onlyRecording || old.sort !== sort || old.platformText !== platformText;
  let recordingCount = prev?.recordingCount ?? 0;
  if (prev && !membership && prev.views !== views) {
    for (let i = 0; i < views.length; i++) {
      const a = prev.views[i], b = views[i];
      if (a === b) continue;
      const x = a.room, y = b.room;
      if (x.id !== y.id || x.platform !== y.platform) {
        membership = true;
        break;
      }
      const recordingChanged = Boolean(a.recording) !== Boolean(b.recording);
      if (recordingChanged) recordingCount += b.recording ? 1 : -1;
      if (x.tags !== y.tags) tags = true;
      if (!namesChanged && label(a) !== label(b)) namesChanged = true;
      if (!reorder) {
        reorder = namesChanged || (sort?.key === "live" && x.isLive !== y.isLive) ||
          ((onlyRecording || sort?.key === "record") && recordingChanged) ||
          (tag !== "all" && x.tags !== y.tags) ||
          (!!needle && (confirmedRoomTitle(a) !== confirmedRoomTitle(b) || x.hostName !== y.hostName ||
            x.roomKey !== y.roomKey || x.note !== y.note || x.tags !== y.tags ||
            x.areaName !== y.areaName || x.canonicalUrl !== y.canonicalUrl));
      }
    }
  }

  let keys = prev?.keys ?? [];
  let counts = prev?.counts ?? {};
  if (membership) {
    keys = [];
    counts = { all: views.length };
    recordingCount = 0;
    for (const { room, recording } of views) {
      keys.push(room.id);
      counts[room.platform] = (counts[room.platform] ?? 0) + 1;
      if (recording) recordingCount++;
    }
  }
  let tagOptions = prev?.tagOptions ?? [];
  if (membership || tags) {
    const byTag = new Map<string, number>();
    for (const { room } of views) {
      if (!room.tags) continue;
      for (const value of parseTags(room.tags)) byTag.set(value, (byTag.get(value) ?? 0) + 1);
    }
    tagOptions = [...byTag].sort((a, b) => b[1] - a[1] || collator.compare(a[0], b[0]))
      .map(([value, count]) => ({ value, label: value, count }));
  }

  // 先按名称稳定排序。房态集中变化时，只需在线性遍历时按优先级分组。
  let byName = prev?.byName ?? [];
  if (membership || namesChanged) {
    byName = views.map((_, i) => i);
    byName.sort((i, j) => collator.compare(label(views[i]), label(views[j])));
  }
  let shown = prev?.shown ?? [];
  if (!sort && !needle && platform === "all" && tag === "all" && !onlyRecording) {
    shown = byName;
  } else if (membership || reorder) {
    const first: number[] = [];
    const last: number[] = [];
    const names = new Map<string, string>();
    for (const i of byName) {
      const view = views[i], room = view.room;
      if (platform !== "all" && room.platform !== platform) continue;
      if (tag !== "all" && !parseTags(room.tags).includes(tag)) continue;
      if (onlyRecording && !view.recording) continue;
      if (needle) {
        if (!names.has(room.platform)) names.set(room.platform, platformText(room.platform));
        const text = [
          confirmedRoomTitle(view), room.hostName, room.roomKey, room.note,
          room.tags, room.areaName ?? "", room.canonicalUrl, names.get(room.platform),
        ].join(" ").toLowerCase();
        if (!text.includes(needle)) continue;
      }
      const active = sort?.key === "live" ? room.isLive : Boolean(view.recording);
      if (!sort || active === (sort.dir === "asc")) first.push(i);
      else last.push(i);
    }
    shown = last.length ? first.concat(last) : first;
  }
  return { views, criteria, keys, counts, recordingCount, tagOptions, byName, shown };
}
