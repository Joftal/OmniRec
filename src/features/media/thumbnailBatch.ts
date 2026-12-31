import type { MediaItem } from "../../lib/bindings/MediaItem";

export function applyThumbnails(items: MediaItem[], batch: ReadonlyMap<string, string>) {
  let next = items;
  for (let i = 0; i < items.length; i++) {
    const url = batch.get(items[i].id);
    if (!url || url === items[i].thumbnailUrl) continue;
    if (next === items) next = items.slice();
    next[i] = { ...items[i], thumbnailUrl: url };
  }
  return next;
}
