import { useCallback, useEffect, useRef, useState } from "react";
import { douyinPoolList, removedRooms, roomAuxCounts } from "../../lib/ipc";
import { useNotify } from "../../lib/notify";

/** 主表只取计数。点击入口后读取明细，关闭时释放列表并作废迟到的响应。 */
function useDetails<T>(fetch: () => Promise<T[]>, revision: number) {
  const notify = useNotify();
  const [items, setItems] = useState<T[]>([]);
  const [open, setOpen] = useState(false);
  const [opening, setOpening] = useState(false);
  const request = useRef(0);
  const refresh = useCallback(async () => {
    const id = ++request.current;
    try {
      const rows = await fetch();
      if (id !== request.current) return;
      setItems(rows);
      setOpen(true);
    } catch (err) {
      if (id === request.current) notify.error(err);
    } finally {
      if (id === request.current) setOpening(false);
    }
  }, [fetch, notify]);
  const change = useCallback((next: boolean) => {
    if (next) {
      setOpening(true);
      void refresh();
    } else {
      request.current++;
      setOpen(false);
      setOpening(false);
      setItems([]);
    }
  }, [refresh]);
  const previous = useRef(revision);
  useEffect(() => {
    if (previous.current !== revision && (open || opening)) void refresh();
    previous.current = revision;
  }, [revision, open, opening, refresh]);
  useEffect(() => () => { request.current++; }, []);
  return { items, setItems, open, opening, change };
}

export function useRoomExtras() {
  const [revision, setRevision] = useState(0);
  const [counts, setCounts] = useState<[number, number]>([0, 0]);
  const removed = useDetails(removedRooms, revision);
  const pool = useDetails(douyinPoolList, revision);
  const notify = useNotify();
  const request = useRef(0);
  // 与主表并行发起，不等完整房间快照返回后再改变工具栏和底栏布局。
  const refresh = useCallback(() => {
    const id = ++request.current;
    setRevision(id);
    void roomAuxCounts().then(value => {
      if (id === request.current) setCounts(value);
    }).catch(err => {
      if (id === request.current) notify.error(err);
    });
  }, [notify]);
  useEffect(() => () => { request.current++; }, []);

  return { refresh, removed, pool, removedCount: counts[0], poolCount: counts[1] };
}
