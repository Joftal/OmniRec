import { formatDroppedFrames, type PlayerStats } from "../watch/playerStats.ts";

/** 回放媒体源身份：片段/版本由 playbackId 区分，滑窗换流由 url 区分。 */
export type ReplayPlaybackSource = {
  playbackId: string;
  url: string;
};

export type ReplayPlaybackInfoRowKey = "resolution" | "bitrate" | "dropped";

export type ReplayPlaybackInfoRow = {
  key: ReplayPlaybackInfoRowKey;
  value: string;
};

/** 同一个片段跨窗 seek 会沿用 playbackId，但 url 变化，因此两者共同构成源标识。 */
export function replayPlaybackSourceKey(source: ReplayPlaybackSource | null | undefined): string {
  if (!source) return "";
  return source.playbackId + "\u0000" + source.url;
}

/** 旧播放器迟到的统计回调必须与当前源完全一致才允许写入页面状态。 */
export function replayPlaybackSourceMatches(
  current: ReplayPlaybackSource | null | undefined,
  capturedKey: string,
): boolean {
  return Boolean(current) && replayPlaybackSourceKey(current) === capturedKey;
}

/**
 * 回放概览的播放信息行：只给已确认的数据，未提供/未知的字段直接省略。
 * 标称码率取自播放器统计，不从档名或分辨率猜测；丢帧复用播放器同一展示格式。
 */
export function replayPlaybackInfoRows(
  stats: PlayerStats | null | undefined,
): ReplayPlaybackInfoRow[] {
  if (!stats) return [];
  const rows: ReplayPlaybackInfoRow[] = [];
  if (
    Number.isFinite(stats.width) &&
    Number.isFinite(stats.height) &&
    stats.width > 0 &&
    stats.height > 0
  ) {
    rows.push({ key: "resolution", value: `${stats.width} × ${stats.height}` });
  }
  if (Number.isFinite(stats.kbps) && stats.kbps > 0) {
    rows.push({ key: "bitrate", value: `${Math.round(stats.kbps)} kbps` });
  }
  const dropped = formatDroppedFrames(stats);
  if (dropped) {
    rows.push({ key: "dropped", value: dropped });
  }
  return rows;
}
