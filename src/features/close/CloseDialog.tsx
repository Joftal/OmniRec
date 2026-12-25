import { useTranslation } from "react-i18next";
import { Button, Switch } from "../../components/ui/Controls";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import type { ActiveTask } from "../../lib/ipc";
import { qualityText } from "../../lib/platformText";

type Props = {
  open: boolean;
  tasks: ActiveTask[];
  armed: boolean;
  busy: boolean;
  onCancel: () => void;
  onDismiss: () => void;
  onArm: () => void;
  onDisarm: () => void;
  onQuitNow: () => void;
};

const KIND_KEY: Record<string, string> = {
  record: "close.kindRecord",
  remux: "close.kindRemux",
  merge: "close.kindMerge",
  danmaku: "close.kindDanmaku",
  burn: "close.kindBurn",
  finalize: "tasks.kindFinalize",
};

// 仅复用现有中英文键，不把任务中心展示模块带入主包。
const POST_MODE_KEY: Record<string, string> = {
  source: "tasks.postModeSource",
  convert: "tasks.postModeConvert",
  custom: "tasks.postModeCustom",
};

function postModeKey(detail: string | null | undefined): string | null {
  const raw = typeof detail === "string" ? detail.trim() : "";
  if (!raw || !Object.prototype.hasOwnProperty.call(POST_MODE_KEY, raw)) return null;
  return POST_MODE_KEY[raw];
}

function closeTaskKindKey(task: Pick<ActiveTask, "kind" | "detail">): string {
  if (task.kind === "post") return postModeKey(task.detail) ?? "tasks.kindPost";
  return KIND_KEY[task.kind] ?? "close.kindTask";
}

function closeTaskDetail(task: Pick<ActiveTask, "kind" | "detail">): string | null {
  const detail = task.detail;
  if (!detail) return null;
  // post/remux 的 detail 是模式枚举：作为类型展示或按原义保留，不再重复原始英文枚举。
  if ((task.kind === "post" || task.kind === "remux") && postModeKey(detail)) {
    return null;
  }
  return qualityText(detail);
}

/// 退出被任务拦下时的提示；任务清空后同一块面板切成「可以安全退出」。
export default function CloseDialog({
  open,
  tasks,
  armed,
  busy,
  onCancel,
  onDismiss,
  onArm,
  onDisarm,
  onQuitNow,
}: Props) {
  const { t } = useTranslation();
  const ready = tasks.length === 0;

  return (
    <Dialog open={open} onOpenChange={(next) => { if (!next && !busy) onDismiss(); }}>
      <DialogContent
        title={ready ? t("close.readyTitle") : t("close.title")}
        description={ready ? t("close.readyBody") : t("close.body", { n: tasks.length })}
      >
        {ready ? null : (
          <ul className="max-h-[220px] divide-y divide-line overflow-auto rounded-card border border-line">
            {tasks.map((task) => {
              const detail = closeTaskDetail(task);
              return (
                <li key={task.id} className="flex items-center gap-3 px-3 py-2.5">
                  <span className="shrink-0 rounded-badge bg-raised px-1.5 py-0.5 text-meta text-muted">
                    {t(closeTaskKindKey(task))}
                  </span>
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-body text-ink">{task.title}</span>
                    {detail ? (
                      <span className="mt-0.5 block truncate text-meta text-faint">{detail}</span>
                    ) : null}
                  </span>
                </li>
              );
            })}
          </ul>
        )}

        {ready ? null : (
          <label className="mt-4 flex items-center justify-between gap-3 rounded-card border border-line px-3 py-2.5">
            <span className="min-w-0">
              <span className="block text-body text-ink">{t("close.autoQuit")}</span>
              <span className="mt-0.5 block text-meta leading-4 text-faint">{t("close.autoQuitHint")}</span>
            </span>
            <Switch
              checked={armed}
              onChange={(next) => (next ? onArm() : onDisarm())}
              label={t("close.autoQuit")}
            />
          </label>
        )}

        <div className="mt-5 flex justify-end gap-2">
          <Button variant="ghost" onClick={onCancel} disabled={busy}>
            {t("close.cancel")}
          </Button>
          {ready ? (
            <Button
              variant="primary"
              loading={busy}
              loadingLabel={t("close.quitting")}
              onClick={onQuitNow}
              disabled={busy}
            >
              {t("close.quitNow")}
            </Button>
          ) : (
            <Button variant="primary" onClick={onArm} disabled={busy || armed}>
              {armed ? t("close.armed") : t("close.waitQuit")}
            </Button>
          )}
        </div>
      </DialogContent>
    </Dialog>
  );
}