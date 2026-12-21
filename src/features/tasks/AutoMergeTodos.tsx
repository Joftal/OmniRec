import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Loader2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { Button, Chip, cx } from "../../components/ui/Controls";
import InlineAlert from "../../components/ui/InlineAlert";
import { describeError } from "../../lib/describeError";
import {
  autoMergeDismiss,
  mergePreview,
  sessionsMerge,
  type AutoMergeItem,
} from "../../lib/ipc";
import { useNotify } from "../../lib/notify";
import {
  mergeNotice,
  mergeOutputSpecInput,
  mergePreviewEntries,
} from "../media/mergeNotice";
import { mediaSpecLabel } from "../recording/mediaSpec";
import { RecordingReportNotice } from "../recording/RecordingReportNotice";
import { useRecordingReports } from "../recording/useRecordingReports";
import {
  autoMergeArchiveText,
  autoMergeSpaceText,
  formatAutoMergeDuration,
  formatAutoMergeSeconds,
  formatAutoMergeSize,
} from "./autoMergePlan";
import { formatTaskMessage } from "./taskEventText";

type AutoMergePreview = Awaited<ReturnType<typeof mergePreview>>;
type GroupAction = "preview" | "dismiss" | "merge";
type AutoMergeDialogPhase = "loading" | "ready" | "preview-error" | "submitting" | "merge-error";

type AutoMergeDialogState = {
  id: number;
  groupId: string;
  title: string;
  sessionIds: string[];
  preview: AutoMergePreview | null;
  phase: AutoMergeDialogPhase;
  error: string | null;
};

/** 浅色弹窗里的规格行，与录像页合并确认框保持一致。 */
function SpecRow({ label, value, mono }: { label: string; value: ReactNode; mono?: boolean }) {
  return (
    <div className="flex items-baseline justify-between gap-3">
      <dt className="shrink-0 text-faint">{label}</dt>
      <dd className={cx("min-w-0 break-words text-right text-ink", mono && "font-mono tabular-nums")}>
        {value}
      </dd>
    </div>
  );
}

function AutoMergeMessage({ message }: { message: string | null }) {
  const { t, i18n } = useTranslation();
  const translate = (key: string, params?: Record<string, string>) =>
    params ? t(key, params) : t(key);
  const display = formatTaskMessage(
    message,
    translate,
    i18n.resolvedLanguage ?? i18n.language,
  );
  if (!display) return null;
  return (
    <span>
      {display.lines.map((line, index) => (
        <span key={index} className={cx("block", index > 0 && "mt-0.5")}>
          {line}
        </span>
      ))}
    </span>
  );
}

/**
 * 298 §6 自动合并待办：只展示后端已保存的建议，不占锁、不自动执行。
 * 用户点「查看方案」才重新调用 mergePreview；明确确认后才携带该次预览 token 调用 sessionsMerge。
 */
export default function AutoMergeTodos({
  items,
  onRefresh,
}: {
  items: AutoMergeItem[];
  onRefresh: () => void;
}) {
  const { t } = useTranslation();
  const notify = useNotify();
  const [actions, setActions] = useState<Record<string, GroupAction>>({});
  const [dialog, setDialog] = useState<AutoMergeDialogState | null>(null);
  const locksRef = useRef(new Map<string, GroupAction>());
  const dialogRef = useRef<AutoMergeDialogState | null>(null);
  const dialogIdRef = useRef(0);
  const previewSeqRef = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      previewSeqRef.current += 1;
      dialogRef.current = null;
    };
  }, []);

  const reportGroupIds = useMemo(() => items.map((item) => item.groupId), [items]);
  const resolveReportEventIds = useCallback(
    (changedId: string) => {
      const ids = [changedId];
      for (const item of items) {
        if (item.sessionIds.includes(changedId) && !ids.includes(item.groupId)) {
          ids.push(item.groupId);
        }
      }
      return ids;
    },
    [items],
  );
  const reportsByGroup = useRecordingReports(reportGroupIds, {
    expandChangedIds: resolveReportEventIds,
  });

  const translate = (key: string, params?: Record<string, string>) =>
    params ? t(key, params) : t(key);

  const acquireAction = (groupId: string, action: GroupAction): boolean => {
    if (locksRef.current.has(groupId)) return false;
    locksRef.current.set(groupId, action);
    setActions((previous) => ({ ...previous, [groupId]: action }));
    return true;
  };

  const releaseAction = (groupId: string, action: GroupAction) => {
    if (locksRef.current.get(groupId) !== action) return;
    locksRef.current.delete(groupId);
    if (!mountedRef.current) return;
    setActions((previous) => {
      if (!(groupId in previous)) return previous;
      const next = { ...previous };
      delete next[groupId];
      return next;
    });
  };

  const commitDialog = (next: AutoMergeDialogState | null) => {
    dialogRef.current = next;
    setDialog(next);
  };

  const patchDialog = (
    id: number,
    patch: Partial<AutoMergeDialogState> | ((current: AutoMergeDialogState) => AutoMergeDialogState),
  ) => {
    const current = dialogRef.current;
    if (!current || current.id !== id) return;
    const next = typeof patch === "function" ? patch(current) : { ...current, ...patch };
    commitDialog(next);
  };

  const fetchPreview = async (dialogId: number, groupId: string, sessionIds: string[]) => {
    const seq = ++previewSeqRef.current;
    patchDialog(dialogId, { preview: null, phase: "loading", error: null });
    try {
      const preview = await mergePreview(sessionIds);
      if (
        !mountedRef.current ||
        seq !== previewSeqRef.current ||
        dialogRef.current?.id !== dialogId
      ) return;
      releaseAction(groupId, "preview");
      patchDialog(dialogId, { preview, phase: "ready", error: null });
    } catch (err) {
      if (
        !mountedRef.current ||
        seq !== previewSeqRef.current ||
        dialogRef.current?.id !== dialogId
      ) return;
      releaseAction(groupId, "preview");
      patchDialog(dialogId, {
        preview: null,
        phase: "preview-error",
        error: describeError(err),
      });
    }
  };

  const openPlan = (item: AutoMergeItem) => {
    if (!acquireAction(item.groupId, "preview")) return;
    const dialogId = ++dialogIdRef.current;
    const sessionIds = [...item.sessionIds];
    commitDialog({
      id: dialogId,
      groupId: item.groupId,
      title: item.title,
      sessionIds,
      preview: null,
      phase: "loading",
      error: null,
    });
    void fetchPreview(dialogId, item.groupId, sessionIds);
  };

  const retryPreview = () => {
    const current = dialogRef.current;
    if (!current || current.phase === "submitting" || current.phase === "ready") return;
    if (!acquireAction(current.groupId, "preview")) return;
    void fetchPreview(current.id, current.groupId, current.sessionIds);
  };

  const closeDialog = () => {
    const current = dialogRef.current;
    if (!current) return;
    previewSeqRef.current += 1;
    commitDialog(null);
    // 提交中的请求继续在后台完成；它的合并锁由请求收尾释放。
    // 只取消尚未确认的预览请求，关闭后迟到的预览结果不会再弹回。
    releaseAction(current.groupId, "preview");
  };

  const confirmMerge = async () => {
    const current = dialogRef.current;
    if (!current || current.phase !== "ready" || !current.preview) return;
    if (!acquireAction(current.groupId, "merge")) return;
    const dialogId = current.id;
    const groupId = current.groupId;
    const sessionIds = [...current.sessionIds];
    const token = current.preview.token;
    patchDialog(dialogId, { phase: "submitting", error: null });
    try {
      const result = await sessionsMerge(sessionIds, token);
      if (!mountedRef.current) return;
      const size = formatAutoMergeSize(result.size);
      const base =
        result.shortfallMs != null
          ? t("media.mergeDoneShort", {
              size,
              seconds: Math.max(1, Math.round(result.shortfallMs / 1000)),
            })
          : t("media.mergeDone", { size });
      // 沿用录像页：输出规格、去重说明、弹幕原始副本与字幕警告都由后端结果决定。
      const outputSpec = mediaSpecLabel(mergeOutputSpecInput(result));
      const { text, warning } = mergeNotice(base, result, outputSpec);
      if (warning) {
        notify.warning(text + " · " + t("media.mergeChatWarning"), warning);
      } else {
        notify.success(text);
      }
      if (dialogRef.current?.id === dialogId) commitDialog(null);
      onRefresh();
    } catch (err) {
      if (!mountedRef.current) return;
      const stillOpen = dialogRef.current?.id === dialogId;
      if (stillOpen) {
        patchDialog(dialogId, { phase: "merge-error", error: describeError(err) });
      }
      notify.error(err, t("media.mergeFailed"));
      onRefresh();
    } finally {
      releaseAction(groupId, "merge");
    }
  };

  const dismiss = async (item: AutoMergeItem) => {
    if (!acquireAction(item.groupId, "dismiss")) return;
    try {
      await autoMergeDismiss(item.groupId);
      if (!mountedRef.current) return;
      notify.info(t("tasks.autoMergeDismissed"));
      onRefresh();
    } catch (err) {
      if (mountedRef.current) notify.error(err);
    } finally {
      releaseAction(item.groupId, "dismiss");
    }
  };

  const current = dialog;
  const preview = current?.preview ?? null;
  const previewOutputSpec = preview ? mediaSpecLabel(mergeOutputSpecInput(preview)) : "";
  const previewNotices = preview ? mergePreviewEntries(preview, translate) : [];
  const submitting = current?.phase === "submitting";
  const losslessPlan = Boolean(preview && !preview.transcode);

  return (
    <>
      {items.length > 0 ? (
        <section className="mt-5">
          <div className="mb-2 flex items-baseline gap-2">
            <h2 className="text-body font-semibold text-ink">{t("tasks.autoMergeTitle")}</h2>
            <span className="text-caption tabular-nums text-faint">{items.length}</span>
            <span className="ml-auto text-meta text-faint">{t("tasks.autoMergeHint")}</span>
          </div>
          <div className="overflow-hidden rounded-panel border border-line bg-surface">
            {items.map((item) => {
              const action = actions[item.groupId];
              const confirm = item.state === "confirm";
              const title = item.title?.trim() || t("tasks.autoMergeUntitled");
              const itemOutputSpec = mediaSpecLabel(mergeOutputSpecInput(item));
              return (
                <div
                  key={item.groupId}
                  className="flex flex-wrap items-start gap-x-3 gap-y-2 border-b border-line px-4 py-3 last:border-b-0"
                >
                  <div className="min-w-0 flex-1 basis-[220px]">
                    <div className="flex min-w-0 flex-wrap items-center gap-2">
                      <Chip
                        size="sm"
                        tone={confirm ? "warn" : "rec"}
                        className="whitespace-nowrap"
                      >
                        {t(confirm ? "tasks.autoMergeConfirmState" : "tasks.autoMergeFailedState")}
                      </Chip>
                      <span
                        className="min-w-0 flex-1 truncate text-body font-medium text-ink"
                        title={title}
                      >
                        {title}
                      </span>
                    </div>
                    <p
                      className="mt-1 min-w-0 break-words text-meta leading-4 text-muted"
                      title={itemOutputSpec}
                    >
                      {itemOutputSpec}
                    </p>
                    <div className="mt-1 text-caption leading-5 text-muted">
                      {t(confirm ? "tasks.autoMergeConfirmHint" : "tasks.autoMergeFailedHint")}
                    </div>
                    {item.message ? (
                      <div className="mt-1 whitespace-pre-line break-words text-meta leading-4 text-muted">
                        <AutoMergeMessage message={item.message} />
                      </div>
                    ) : null}
                    <RecordingReportNotice
                      report={reportsByGroup[item.groupId]}
                      detail
                      className="mt-1.5"
                    />
                  </div>
                  <div className="flex shrink-0 flex-wrap items-center justify-end gap-1">
                    {confirm ? (
                      <Button
                        size="sm"
                        variant="secondary"
                        disabled={action != null}
                        loading={action === "preview" || action === "merge"}
                        loadingLabel={t(
                          action === "merge" ? "media.merging" : "tasks.autoMergeChecking",
                        )}
                        onClick={() => openPlan(item)}
                      >
                        {t("tasks.autoMergeViewPlan")}
                      </Button>
                    ) : null}
                    <Button
                      size="sm"
                      variant="ghost"
                      disabled={action != null}
                      loading={action === "dismiss"}
                      loadingLabel={t("tasks.autoMergeDismissing")}
                      onClick={() => void dismiss(item)}
                    >
                      {t("tasks.autoMergeDismiss")}
                    </Button>
                  </div>
                </div>
              );
            })}
          </div>
        </section>
      ) : null}

      <Dialog
        open={dialog !== null}
        onOpenChange={(open) => {
          if (!open) closeDialog();
        }}
      >
        <DialogContent
          title={t(losslessPlan ? "tasks.autoMergeLosslessTitle" : "media.mergeTranscodeTitle")}
          description={losslessPlan ? undefined : t("media.mergeTranscodeDesc")}
          size="md"
        >
          {current ? (
            <div className="space-y-3">
              <div className="min-w-0 truncate text-caption font-medium text-ink" title={current.title}>
                {current.title?.trim() || t("tasks.autoMergeUntitled")}
              </div>

              {current.phase === "loading" ? (
                <div
                  role="status"
                  className="flex items-center gap-2 rounded-card border border-line bg-raised/50 px-3 py-4 text-caption text-muted"
                >
                  <Loader2 className="h-4 w-4 animate-spin" aria-hidden="true" />
                  {t("tasks.autoMergeLoadingPlan")}
                </div>
              ) : current.phase === "preview-error" ? (
                <>
                  <InlineAlert tone="error">
                    <span className="block break-words">{t("tasks.autoMergePreviewFailed")}</span>
                    {current.error ? (
                      <span className="mt-0.5 block break-words text-meta">{current.error}</span>
                    ) : null}
                  </InlineAlert>
                  <div className="flex justify-end gap-2 pt-1">
                    <Button variant="ghost" onClick={closeDialog}>
                      {t("media.cancel")}
                    </Button>
                    <Button variant="primary" onClick={retryPreview}>
                      {t("media.mergeRetry")}
                    </Button>
                  </div>
                </>
              ) : preview ? (
                <>
                  {preview.transcode ? (
                    <>
                      <dl className="space-y-1.5 rounded-card border border-line bg-raised/50 px-3 py-2.5 text-caption">
                        <SpecRow
                          label={t("media.mergeSpecOutput")}
                          value={t("media.mergeSpecOutputValue")}
                        />
                        <SpecRow
                          label={t("media.mergeSpecResolution")}
                          value={previewOutputSpec}
                        />
                        <SpecRow
                          label={t("media.mergeSpecFps")}
                          value={t("media.mergeSpecFpsValue")}
                        />
                        <SpecRow
                          label={t("media.mergeSpecDuration")}
                          value={formatAutoMergeDuration(preview.durationMs)}
                          mono
                        />
                        {preview.removedMs > 0 ? (
                          <SpecRow
                            label={t("media.mergeSpecRemoved")}
                            value={t("media.mergeSpecRemovedValue", {
                              seconds: formatAutoMergeSeconds(preview.removedMs),
                            })}
                            mono
                          />
                        ) : null}
                        <SpecRow
                          label={t("media.mergeSpecSpace")}
                          value={autoMergeSpaceText(preview, translate)}
                        />
                        <SpecRow
                          label={t("media.mergeSpecArchive")}
                          value={autoMergeArchiveText(preview, translate)}
                        />
                      </dl>
                      {preview.legacyClips > 0 ? (
                        <p className="break-words text-meta leading-4 text-muted">
                          {t("media.mergeLegacyClips", { n: preview.legacyClips })}
                        </p>
                      ) : null}
                      <p className="text-meta leading-4 text-faint">{t("media.mergeSpecNote")}</p>
                    </>
                  ) : (
                    <>
                      <InlineAlert tone="info">{t("tasks.autoMergeLosslessChanged")}</InlineAlert>
                      <dl className="space-y-1.5 rounded-card border border-line bg-raised/50 px-3 py-2.5 text-caption">
                        <SpecRow
                          label={t("media.mergeSpecOutput")}
                          value={t("tasks.autoMergeLosslessOutput")}
                        />
                        <SpecRow
                          label={t("media.mergeSpecResolution")}
                          value={previewOutputSpec}
                        />
                        {preview.durationMs > 0 ? (
                          <SpecRow
                            label={t("media.mergeSpecDuration")}
                            value={formatAutoMergeDuration(preview.durationMs)}
                            mono
                          />
                        ) : null}
                        {preview.removedMs > 0 ? (
                          <SpecRow
                            label={t("media.mergeSpecRemoved")}
                            value={t("media.mergeSpecRemovedValue", {
                              seconds: formatAutoMergeSeconds(preview.removedMs),
                            })}
                            mono
                          />
                        ) : null}
                        <SpecRow
                          label={t("media.mergeSpecArchive")}
                          value={autoMergeArchiveText(preview, translate)}
                        />
                      </dl>
                      {preview.legacyClips > 0 ? (
                        <p className="break-words text-meta leading-4 text-muted">
                          {t("media.mergeLegacyClips", { n: preview.legacyClips })}
                        </p>
                      ) : null}
                    </>
                  )}

                  <RecordingReportNotice
                    report={reportsByGroup[current.groupId]}
                    detail
                  />

                  {previewNotices.length > 0 ? (
                    <div role="status" className="space-y-0.5 text-meta leading-4">
                      {previewNotices.map((entry, index) => (
                        <p
                          key={index}
                          className={cx(
                            "break-words",
                            entry.kind === "removed" ? "text-muted" : "text-warn",
                          )}
                        >
                          {entry.text}
                        </p>
                      ))}
                    </div>
                  ) : preview.retained > 0 ? (
                    <p role="status" className="break-words text-meta leading-4 text-warn">
                      {t("media.mergeRetained", { n: preview.retained })}
                    </p>
                  ) : null}

                  {current.phase === "merge-error" ? (
                    <InlineAlert tone="error">
                      <span className="block">
                        {t("media.mergeFailed")} · {t("media.mergeUnchanged")}
                      </span>
                      {current.error ? (
                        <span className="mt-0.5 block break-words text-meta">{current.error}</span>
                      ) : null}
                    </InlineAlert>
                  ) : null}

                  <InlineAlert tone="info">{t("media.mergeKeepOriginals")}</InlineAlert>

                  <div className="flex justify-end gap-2 pt-1">
                    <Button variant="ghost" onClick={closeDialog}>
                      {t(submitting ? "media.mergeBackground" : "media.cancel")}
                    </Button>
                    {current.phase === "merge-error" ? (
                      <Button variant="primary" onClick={retryPreview}>
                        {t("media.mergeRetry")}
                      </Button>
                    ) : (
                      <Button
                        variant="primary"
                        loading={submitting}
                        loadingLabel={t("media.merging")}
                        disabled={submitting || actions[current.groupId] != null}
                        onClick={() => void confirmMerge()}
                      >
                        {preview.transcode
                          ? t("media.mergeTranscodeConfirm")
                          : t("tasks.autoMergeConfirmLossless")}
                      </Button>
                    )}
                  </div>
                </>
              ) : null}
            </div>
          ) : null}
        </DialogContent>
      </Dialog>
    </>
  );
}
