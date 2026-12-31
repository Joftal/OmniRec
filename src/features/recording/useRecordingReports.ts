import { listen } from "@tauri-apps/api/event";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  EVENT_RECORDING_REPORT_CHANGED,
  isTauri,
  recordingReports,
  type RecordingReport,
} from "../../lib/ipc";
import {
  createRecordingReportBatcher,
  mergeReportResults,
  normalizeReportIds,
} from "./recordingReport";

const reportBatcher = createRecordingReportBatcher(recordingReports);

export type RecordingReportLoadOptions = {
  /** 单个详情只展示一份录制时，任何组变化都应刷新它（请求 ID 可能是会话 ID）。 */
  anyEvent?: boolean;
  enabled?: boolean;
  /** 事件可能带组 ID 或会话 ID；返回需要刷新的当前查询 ID（如会话所属的组 ID）。 */
  expandChangedIds?: (changedId: string) => readonly string[];
};

/**
 * 按当前可见/打开项的 ID 批量加载录制报告，只在对应组/会话的变化事件到达时刷新。
 * 不轮询；ID 或详情切换后，迟到响应会被丢弃。并发刷新仍由共享批处理器合并请求。
 */
export function useRecordingReports(
  idsInput: readonly (string | null | undefined)[],
  options?: RecordingReportLoadOptions,
): Record<string, RecordingReport> {
  const normalizedKey = normalizeReportIds(idsInput).join("\u0000");
  const ids = useMemo(
    () => (normalizedKey ? normalizedKey.split("\u0000") : []),
    [normalizedKey],
  );
  const hasTauri = isTauri();
  const enabled = options?.enabled !== false && hasTauri;
  const anyEvent = Boolean(options?.anyEvent);
  const [reports, setReports] = useState<Record<string, RecordingReport>>({});
  const activeIdsRef = useRef(ids);
  const expandChangedIdsRef = useRef(options?.expandChangedIds);
  expandChangedIdsRef.current = options?.expandChangedIds;
  const anyEventRef = useRef(anyEvent);
  anyEventRef.current = anyEvent;
  const idTokensRef = useRef(new Map<string, number>());
  const tokenSeqRef = useRef(0);
  const mountedRef = useRef(true);

  useLayoutEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      idTokensRef.current.clear();
    };
  }, []);

  const load = useCallback((targetIds: string[]) => {
    if (!isTauri() || targetIds.length === 0) return;
    const tokens = new Map<string, number>();
    for (const id of targetIds) {
      const token = ++tokenSeqRef.current;
      idTokensRef.current.set(id, token);
      tokens.set(id, token);
    }
    void reportBatcher
      .load(targetIds)
      .then((fresh) => {
        if (!mountedRef.current) return;
        const accepted: string[] = [];
        for (const id of tokens.keys()) {
          if (idTokensRef.current.get(id) === tokens.get(id)) accepted.push(id);
        }
        if (accepted.length === 0) return;
        setReports((previous) =>
          mergeReportResults(previous, activeIdsRef.current, accepted, fresh),
        );
      })
      .catch(() => {
        // 保留上次结果，下次窗口变化或收到事件再查，不能删除更新请求的令牌。
        for (const [id, token] of tokens) {
          if (idTokensRef.current.get(id) === token) idTokensRef.current.delete(id);
        }
      });
  }, []);

  useLayoutEffect(() => {
    activeIdsRef.current = enabled ? ids : [];
    if (!enabled || ids.length === 0) {
      idTokensRef.current.clear();
      setReports((prev) => (Object.keys(prev).length === 0 ? prev : {}));
      return;
    }
    // 相邻滚动窗口往往只差一行。保留交集的结果和在途请求，离开再进入必须换令牌。
    const active = new Set(ids);
    for (const id of idTokensRef.current.keys()) {
      if (!active.has(id)) idTokensRef.current.delete(id);
    }
    setReports((prev) => {
      const next: Record<string, RecordingReport> = {};
      for (const id of ids) {
        if (Object.prototype.hasOwnProperty.call(prev, id)) next[id] = prev[id];
      }
      return Object.keys(next).length === Object.keys(prev).length ? prev : next;
    });
    load(ids.filter(id => !idTokensRef.current.has(id)));
  }, [enabled, ids, load]);

  const hasIds = ids.length > 0;
  // 事件订阅只随“是否启用/是否有关注项”切换，不随所选 Run 的 ID 变化反复重建。
  useEffect(() => {
    if (!enabled || !hasIds || !isTauri()) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listen<string>(EVENT_RECORDING_REPORT_CHANGED, (event) => {
      if (disposed) return;
      const currentIds = activeIdsRef.current;
      if (currentIds.length === 0) return;
      const changedId = typeof event.payload === "string" ? event.payload.trim() : "";
      const expanded = expandChangedIdsRef.current?.(changedId) ?? [changedId];
      const targets = currentIds.filter((id) => expanded.includes(id));
      if (targets.length > 0) {
        load(targets);
      } else if (anyEventRef.current) {
        load(currentIds);
      }
    })
      .then((off) => {
        if (disposed) off();
        else unlisten = off;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [enabled, hasIds, load]);

  return reports;
}
