import { useCallback, useLayoutEffect, useMemo, useRef, useState, type ReactNode, type RefObject } from "react";
import { ROW_H, rowOffsets, rowWindow } from "./rowWindow";

type Props<T> = {
  items: readonly T[];
  getKey: (item: T) => string;
  renderRow: (item: T) => ReactNode;
  /** 默认直接父元素滚动。表头与列表共用外层滚动区时显式指定。 */
  scroller?: RefObject<HTMLDivElement | null>;
  filterKey?: string;
  estimate?: number;
  onWindowChange?: (indices: number[]) => void;
};

export const byRoom = (item: { room: { id: string } }) => item.room.id;
export const byUid = (item: { uid: string }) => item.uid;

/** 动态测高，保留正在编辑或键盘聚焦的行。只在滚过行边界时更新 React。 */
export default function VirtualRows<T>({
  items, getKey, renderRow, scroller, filterKey, estimate = ROW_H, onWindowChange,
}: Props<T>) {
  const container = useRef<HTMLDivElement>(null);
  const scrollNode = useCallback(() => scroller?.current ?? container.current?.parentElement, [scroller]);
  const heights = useRef(new Map<string, number>());
  const [revision, setRevision] = useState(0);
  const [pinned, setPinned] = useState<string>();
  const [indices, setIndices] = useState<number[]>([]);
  const ids = useMemo(() => items.map(getKey), [items, getKey]);
  const offsets = useMemo(() => rowOffsets(ids, heights.current, estimate), [ids, revision, estimate]);

  useLayoutEffect(() => {
    const scroll = scrollNode();
    if (scroll) scroll.scrollTop = 0;
  }, [filterKey, scrollNode]);

  useLayoutEffect(() => {
    if (heights.current.size > ids.length + 64) {
      const current = new Set(ids);
      for (const id of heights.current.keys()) if (!current.has(id)) heights.current.delete(id);
    }
    if (pinned && !ids.includes(pinned)) setPinned(undefined);
  }, [ids, pinned]);

  useLayoutEffect(() => {
    const scroll = scrollNode();
    if (!scroll) return;
    let frame = 0;
    const pin = pinned ? ids.indexOf(pinned) : -1;
    const update = () => {
      frame = 0;
      const next = rowWindow(offsets, Math.max(0, scroll.scrollTop), scroll.clientHeight, pin);
      setIndices(prev => prev.length === next.length && prev.every((n, i) => n === next[i]) ? prev : next);
    };
    const request = () => { if (!frame) frame = requestAnimationFrame(update); };
    const resize = new ResizeObserver(request);
    resize.observe(scroll);
    scroll.addEventListener("scroll", request, { passive: true });
    update();
    return () => {
      scroll.removeEventListener("scroll", request);
      resize.disconnect();
      cancelAnimationFrame(frame);
    };
  }, [scrollNode, filterKey, ids, offsets, pinned]);

  useLayoutEffect(() => { onWindowChange?.(indices); }, [onWindowChange, indices]);

  const measure = useMemo(() => new ResizeObserver(entries => {
    const scroll = scrollNode();
    let delta = 0;
    let changed = false;
    for (const entry of entries) {
      const row = entry.target as HTMLDivElement;
      const id = row.dataset.rowId;
      if (!id || !row.isConnected) continue;
      const height = entry.contentRect.height;
      const previous = heights.current.get(id) ?? estimate;
      if (height <= 0 || height === previous) continue;
      heights.current.set(id, height);
      if (scroll && row.offsetTop + previous <= scroll.scrollTop) delta += height - previous;
      changed = true;
    }
    if (scroll && delta) scroll.scrollTop += delta;
    if (changed) setRevision(n => n + 1);
  }), [scrollNode, estimate]);
  const observe = useCallback((row: HTMLDivElement | null) => {
    if (!row) return;
    measure.observe(row);
    return () => measure.unobserve(row);
  }, [measure]);

  return (
    <div ref={container} className="relative" style={{ height: offsets[ids.length], overflowAnchor: "none" }}>
      {indices.map(index => index < items.length && (
        <div
          key={ids[index]}
          ref={observe}
          data-row-id={ids[index]}
          className="absolute inset-x-0"
          style={{ top: offsets[index] }}
          onFocus={() => setPinned(ids[index])}
          // 在冒泡阶段释放离屏行，先让备注和标签的 onBlur 发出保存请求。
          onBlur={event => {
            if (!event.currentTarget.contains(event.relatedTarget)) setPinned(undefined);
          }}
        >
          {renderRow(items[index])}
        </div>
      ))}
    </div>
  );
}
