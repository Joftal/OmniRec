import { useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { Checkbox } from "../../components/arc/checkbox/checkbox";
import { Button, Switch, cx } from "../../components/ui/Controls";
import InlineAlert from "../../components/ui/InlineAlert";
import { useNotify } from "../../lib/notify";
import { usePlatformImage } from "../../lib/platformImage";
import {
  describeError,
  douyinPoolRemove,
  douyinPoolUpdate,
  type DouyinFollow,
} from "../../lib/ipc";

type Props = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** 待首播关注池快照，由监控页统一拉取。 */
  items: DouyinFollow[];
  /** 开关或移出后通知监控页刷新计数与列表。 */
  onChanged?: () => void | Promise<void>;
};

function PoolAvatar({ item }: { item: DouyinFollow }) {
  const src = usePlatformImage("douyin", item.avatarUrl);
  const [failed, setFailed] = useState<string | null>(null);
  const initial = (item.uname || "?").slice(0, 1).toUpperCase();
  if (!src || failed === src) {
    return (
      <span className="grid h-8 w-8 shrink-0 place-items-center rounded-full border border-line bg-raised text-caption font-medium text-muted">
        {initial}
      </span>
    );
  }
  return (
    <img
      src={src}
      alt=""
      loading="lazy"
      referrerPolicy="no-referrer"
      onError={() => setFailed(src)}
      className="h-8 w-8 shrink-0 rounded-full border border-line object-cover"
    />
  );
}

/**
 * 抖音待首播关注池管理弹窗。
 *
 * 展示全部尚未转成正式房间的关注项：可逐项切换「开播自动录制」、单行移出，
 * 也可全选/多选批量移出。列表移空后保留弹窗展示空态并通知监控页刷新入口计数。
 */
export default function DouyinPoolDialog({ open, onOpenChange, items, onChanged }: Props) {
  const { t } = useTranslation();
  const notify = useNotify();
  const [rows, setRows] = useState<DouyinFollow[]>(items);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [busy, setBusy] = useState(false);
  const [actionError, setActionError] = useState("");

  // 每次打开都从最新快照复位；外部刷新（开播转正、重新导入）时同步行与选择。
  useEffect(() => {
    if (!open) return;
    setRows(items);
    setSelected(new Set());
    setActionError("");
    // 仅在打开瞬间复位，后续 items 变化由下面的同步 effect 处理。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);

  useEffect(() => {
    if (!open) return;
    setRows(items);
    setSelected((current) => {
      const valid = new Set(items.map((item) => item.uid));
      const next = new Set([...current].filter((uid) => valid.has(uid)));
      return next.size === current.size ? current : next;
    });
  }, [items, open]);

  const allSelected = rows.length > 0 && rows.every((item) => selected.has(item.uid));
  const someSelected = rows.some((item) => selected.has(item.uid));

  const unnamed = t("monitor.pool.unnamed");
  const displayName = useMemo(
    () => (item: DouyinFollow) => item.uname.trim() || unnamed,
    [unnamed],
  );

  function toggle(uid: string) {
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(uid)) next.delete(uid);
      else next.add(uid);
      return next;
    });
  }

  function toggleAll() {
    if (rows.length === 0) return;
    setSelected((current) => {
      if (allSelected) return new Set();
      const next = new Set(current);
      for (const item of rows) next.add(item.uid);
      return next;
    });
  }

  async function toggleAutoRecord(item: DouyinFollow, next: boolean) {
    if (busy) return;
    setBusy(true);
    setActionError("");
    try {
      const updated = await douyinPoolUpdate(item.uid, true, next);
      if (updated) {
        setRows((current) =>
          current.map((row) =>
            row.uid === item.uid ? { ...row, monitor: true, autoRecord: next } : row,
          ),
        );
      }
      await onChanged?.();
    } catch (err) {
      setActionError(describeError(err));
      notify.error(err);
    } finally {
      setBusy(false);
    }
  }

  async function removeItems(uids: string[]) {
    if (uids.length === 0 || busy) return;
    setBusy(true);
    setActionError("");
    try {
      const removed = await douyinPoolRemove(uids);
      if (removed > 0) {
        const gone = new Set(uids);
        setRows((current) => current.filter((item) => !gone.has(item.uid)));
        setSelected((current) => {
          const next = new Set(current);
          for (const uid of uids) next.delete(uid);
          return next;
        });
      }
      await onChanged?.();
    } catch (err) {
      setActionError(describeError(err));
      notify.error(err);
    } finally {
      setBusy(false);
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        title={t("monitor.pool.title")}
        description={t("monitor.pool.description")}
        size="md"
      >
        <div className="flex max-h-[min(520px,calc(100dvh-220px))] min-h-[280px] flex-col">
          {actionError ? (
            <InlineAlert tone="error" className="mb-3">
              {actionError}
            </InlineAlert>
          ) : null}

          {rows.length === 0 ? (
            <div className="grid min-h-48 flex-1 place-items-center rounded-card border border-line bg-raised/40 px-4 text-center">
              <div>
                <div className="text-body font-medium text-ink">
                  {t("monitor.pool.emptyTitle")}
                </div>
                <div className="mt-1 text-caption text-muted">{t("monitor.pool.emptyBody")}</div>
              </div>
            </div>
          ) : (
            <>
              <div className="flex items-center gap-2 border-b border-line py-2">
                <Checkbox
                  checked={allSelected ? true : someSelected ? "indeterminate" : false}
                  disabled={busy}
                  onCheckedChange={toggleAll}
                  aria-label={t("monitor.pool.selectAll")}
                />
                <button
                  type="button"
                  onClick={toggleAll}
                  disabled={busy}
                  className="focus-ring rounded-ctl px-1 text-body text-muted hover:text-ink disabled:opacity-50"
                >
                  {t("monitor.pool.selectAll")}
                </button>
                <span className="tnum text-caption text-faint">
                  {t("monitor.pool.selected", { n: selected.size })}
                </span>
                {selected.size > 0 ? (
                  <button
                    type="button"
                    onClick={() => setSelected(new Set())}
                    disabled={busy}
                    className="focus-ring rounded-ctl px-1 text-caption text-faint hover:text-ink disabled:opacity-50"
                  >
                    {t("monitor.importFollow.clear")}
                  </button>
                ) : null}
                <Button
                  size="sm"
                  variant="secondary"
                  disabled={busy || selected.size === 0}
                  onClick={() => void removeItems(Array.from(selected))}
                  className="ml-auto"
                >
                  {t("monitor.pool.removeSelected", { n: selected.size })}
                </Button>
              </div>

              <div className="min-h-0 flex-1 overflow-auto py-1">
                {rows.map((item) => {
                  const name = displayName(item);
                  const checked = selected.has(item.uid);
                  return (
                    <div
                      key={item.uid}
                      className={cx(
                        "flex min-w-0 items-center gap-3 rounded-card px-2 py-2 transition-colors",
                        "hover:bg-raised/60",
                      )}
                    >
                      <Checkbox
                        checked={checked}
                        disabled={busy}
                        onCheckedChange={() => toggle(item.uid)}
                        aria-label={name}
                      />
                      <PoolAvatar item={item} />
                      <div className="min-w-0 flex-1 overflow-hidden">
                        <div
                          className="min-w-0 truncate text-body font-medium text-ink"
                          title={name}
                        >
                          {name}
                        </div>
                        <div className="mt-0.5 truncate text-caption text-faint">
                          {t("monitor.pool.waiting")}
                        </div>
                      </div>
                      <div className="flex shrink-0 items-center gap-2">
                        <span className="hidden text-caption text-muted sm:inline">
                          {t("monitor.pool.autoRecord")}
                        </span>
                        <Switch
                          checked={item.autoRecord}
                          disabled={busy}
                          onChange={(next) => void toggleAutoRecord(item, next)}
                          label={t("monitor.pool.autoRecordAria", { name })}
                        />
                        <Button
                          size="sm"
                          variant="ghost"
                          disabled={busy}
                          onClick={() => void removeItems([item.uid])}
                        >
                          {t("monitor.pool.remove")}
                        </Button>
                      </div>
                    </div>
                  );
                })}
              </div>
            </>
          )}

          <div className="mt-3 flex justify-end border-t border-line pt-3">
            <Button size="lg" variant="secondary" onClick={() => onOpenChange(false)}>
              {t("monitor.pool.close")}
            </Button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}
