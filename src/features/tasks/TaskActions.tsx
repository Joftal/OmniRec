import { useTranslation } from "react-i18next";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { Button } from "../../components/ui/Controls";
import {
  retryConfirmTarget,
  taskActionCopy,
  type ActionRequest,
} from "./taskListLogic";

/** 操作确认：停录、取消与重试都在这里二次确认；确认前可放弃，确认后由页面按最新快照复核。 */
export default function TaskActionConfirmDialog({
  request,
  busy = false,
  restoreFocus = true,
  onConfirm,
  onCancel,
}: {
  request: ActionRequest | null;
  busy?: boolean;
  /** 有显式来源的确认框由任务控制器独占归还；无来源兼容路径保留共享 Dialog 归还。 */
  restoreFocus?: boolean;
  onConfirm: () => void;
  onCancel: () => void;
}) {
  const { t } = useTranslation();
  const copy = request ? taskActionCopy(t, request) : null;
  const target = request ? retryConfirmTarget(request) : null;
  return (
    <Dialog
      open={request != null}
      restoreFocus={restoreFocus}
      onOpenChange={(open) => {
        if (!open) onCancel();
      }}
    >
      {request && copy ? (
        <DialogContent
          title={copy.title}
          description={copy.description}
          size="sm"
          enterScale={0.98}
          role="alertdialog"
        >
          <div className="tasks-confirm-summary">
            <div className="tasks-confirm-host" title={request.host}>{request.host}</div>
            <div className="tasks-confirm-title" title={request.title || "—"}>{request.title || "—"}</div>
            <div className="tasks-confirm-meta">
              {request.platformLabel}
              <span aria-hidden="true"> · </span>
              {t("tasks.confirmRoomMeta", { room: request.roomKey || "—" })}
            </div>
            {target ? (
              <div className="flex min-w-0 flex-wrap items-baseline gap-x-1 gap-y-0.5 text-caption text-ink-soft">
                <span className="min-w-0 wrap-anywhere font-medium">{target.clipLabel}</span>
                <span aria-hidden="true" className="text-faint">·</span>
                <span className="min-w-0 wrap-anywhere text-muted">{target.kindLabel}</span>
              </div>
            ) : null}
            {request.lines.length > 0 ? (
              <div className="tasks-confirm-lines">
                {request.lines.map((line, index) => (
                  <p key={index} className="whitespace-pre-line break-words wrap-anywhere">{line}</p>
                ))}
              </div>
            ) : null}
          </div>
          <div className="tasks-confirm-actions">
            <Button size="sm" variant="ghost" disabled={busy} onClick={onCancel}>
              {copy.cancelLabel}
            </Button>
            <Button
              size="sm"
              variant={request.kind === "retry" ? "primary" : "danger"}
              disabled={busy}
              loading={busy}
              loadingLabel={t("tasks.confirmWorking")}
              onClick={onConfirm}
            >
              {copy.confirmLabel}
            </Button>
          </div>
        </DialogContent>
      ) : null}
    </Dialog>
  );
}
