import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { ChevronRight, Loader2 } from "lucide-react";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { SearchField } from "../../components/arc/search-field/search-field";
import { Button, Switch, cx } from "../../components/ui/Controls";
import { PageChip } from "../../components/ui/PageShell";
import {
  isTauri,
  taskEventSearch,
  taskEventsExport,
  type TaskEventHit,
  type TaskEventSearch,
} from "../../lib/ipc";
import { useNotify } from "../../lib/notify";
import { datetime as formatTime } from "../recording/recordingTime";
import { stateLabel } from "./runStatus";
import { taskEventCsvFilename } from "./taskEventCsvFilename";
import {
  formatTaskFailureDisplay,
  formatTaskMessage,
} from "./taskEventText";
import {
  platformName,
  stageLabel,
  taskMessageTranslator,
} from "./TaskPresentation";
import {
  acceptedPlatform,
  createRequestGuard,
  eventSearchPhase,
  mergePlatformOptions,
  runEventSearchExport,
} from "./taskDetail.ts";

export type TaskEventSearchDialogProps = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  initialPlatform: string | null;
  onOpenFiles?: (roomId: string) => void;
  /** 由任务中心真实平台快照传入，不使用写死的平台列。 */
  platformIds: string[];
  /** 主页面按命中定位当前已加载的关联任务并进入时间线。 */
  onLocate: (hit: TaskEventHit) => void;
};

export default function TaskEventSearchDialog({
  open,
  onOpenChange,
  initialPlatform,
  onOpenFiles,
  platformIds,
  onLocate,
}: TaskEventSearchDialogProps) {
  const { t, i18n } = useTranslation();
  const notify = useNotify();
  const [query, setQuery] = useState("");
  const [onlyFailed, setOnlyFailed] = useState(false);
  const [platform, setPlatform] = useState<string | null>(() =>
    acceptedPlatform(initialPlatform, platformIds),
  );
  const [result, setResult] = useState<TaskEventSearch | null>(null);
  const [loading, setLoading] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [failed, setFailed] = useState(false);
  const seq = useRef(createRequestGuard());
  const searchTimer = useRef<number | undefined>(undefined);
  const exportLock = useRef(false);
  const wasOpen = useRef(false);
  const searchInputRef = useRef<HTMLInputElement | null>(null);

  // 平台选项和当前筛选只接受 props.platformIds 内的真实平台；历史未知平台记录仍在全部平台查询中返回。
  const platformOptions = useMemo(() => mergePlatformOptions(platformIds), [platformIds]);
  const activePlatform = acceptedPlatform(platform, platformIds);

  // 每次打开都从当前平台筛选开始，但不要在输入过程中被外部筛选重置。
  useLayoutEffect(() => {
    if (open && !wasOpen.current) {
      setQuery("");
      setOnlyFailed(false);
      setPlatform(acceptedPlatform(initialPlatform, platformIds));
      setResult(null);
      setFailed(false);
    }
    wasOpen.current = open;
  }, [open, initialPlatform, platformIds]);

  // 实际平台列表刷新后，已不存在或过期的平台选择清空为“全部平台”。
  useLayoutEffect(() => {
    if (platform !== activePlatform) setPlatform(activePlatform);
  }, [platform, activePlatform]);

  const runSearch = useCallback(async () => {
    if (!isTauri()) return;
    window.clearTimeout(searchTimer.current);
    const id = seq.current.next();
    setLoading(true);
    setFailed(false);
    setResult(null);
    try {
      const next = await taskEventSearch(query, onlyFailed, activePlatform);
      if (seq.current.isCurrent(id)) setResult(next);
    } catch {
      if (seq.current.isCurrent(id)) setFailed(true);
    } finally {
      if (seq.current.isCurrent(id)) setLoading(false);
    }
  }, [query, onlyFailed, activePlatform]);

  useLayoutEffect(() => {
    setResult(null);
    setFailed(false);
    setLoading(false);
    if (!open || !isTauri()) return;
    searchTimer.current = window.setTimeout(() => void runSearch(), 250);
    return () => {
      seq.current.cancel();
      window.clearTimeout(searchTimer.current);
    };
  }, [open, runSearch]);

  const exportCsv = async () => {
    if (!isTauri() || !open || !result?.total || loading || failed || exportLock.current) return;
    const id = seq.current.current();
    await runEventSearchExport({
      lock: exportLock,
      isCurrent: () => seq.current.isCurrent(id),
      setExporting,
      save: async () => {
        const { save } = await import("@tauri-apps/plugin-dialog");
        return save({
          defaultPath: taskEventCsvFilename(new Date()),
          filters: [{ name: "CSV", extensions: ["csv"] }],
        });
      },
      exportEvents: (path) =>
        taskEventsExport(
          path,
          query,
          onlyFailed,
          activePlatform,
          i18n.resolvedLanguage ?? i18n.language,
        ),
      onExported: (exported) => {
        if (exported.total > exported.written) {
          notify.warning(
            t("tasks.eventSearchExportTruncated", { written: exported.written, total: exported.total }),
          );
        } else {
          notify.success(t("tasks.eventSearchExported", { n: exported.written }));
        }
      },
      onError: (error) => notify.error(error),
    });
  };

  const resetFilters = () => {
    setQuery("");
    setOnlyFailed(false);
    setPlatform(null);
    searchInputRef.current?.focus();
  };

  const hitLabel = (hit: TaskEventHit) =>
    hit.hostName || hit.roomTitle || t("tasks.eventSearchNoRoom");

  const locateHit = (hit: TaskEventHit) => {
    // 只交给主页面尝试定位；只有主页面找到关联场次并收起弹窗时才关闭，失败保留当前条件与结果。
    onLocate(hit);
  };

  const phase = eventSearchPhase({ loading, failed, result });
  const statusText =
    phase === "loading"
      ? t("tasks.eventSearchLoading")
      : phase === "error"
        ? t("tasks.eventSearchError")
        : result
          ? t("tasks.eventSearchCount", { total: result.total, shown: result.hits.length })
          : "";

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        title={t("tasks.eventSearchTitle")}
        description={t("tasks.eventSearchHint")}
        size="lg"
        enterScale={1}
        onEscapeKeyDown={(event) => {
          // 搜索框有内容时先清空再关闭，避免一次 Esc 直接丢掉输入与结果。
          if (!query) return;
          event.preventDefault();
          setQuery("");
          searchInputRef.current?.focus();
        }}
      >
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (!loading) void runSearch();
          }}
          className="flex gap-2"
        >
          <SearchField
            ref={searchInputRef}
            autoFocus
            label={t("tasks.eventSearchPlaceholder")}
            hideLabel
            value={query}
            onValueChange={setQuery}
            placeholder={t("tasks.eventSearchPlaceholder")}
            clearLabel={t("common.clear")}
            spellCheck={false}
            rootClassName="min-w-0 flex-1"
          />
          <Button
            size="md"
            type="submit"
            variant="primary"
            loading={loading}
            disabled={loading}
          >
            {t("tasks.eventSearchAction")}
          </Button>
        </form>

        <div
          role="group"
          aria-label={t("taskDetail.eventSearchPlatformLabel")}
          className="mt-3 flex flex-wrap items-center gap-1.5"
        >
          {platformOptions.map((item) => (
            <PageChip key={item ?? "all"} active={activePlatform === item} onClick={() => setPlatform(item)}>
              {item ? platformName(t, item) : t("tasks.eventSearchAllPlatforms")}
            </PageChip>
          ))}
        </div>
        {activePlatform ? (
          <p role="note" className="mt-1.5 text-meta leading-4 text-muted">
            {t("taskDetail.eventSearchUnplatformedHint")}
          </p>
        ) : null}

        <div className="mt-2 flex flex-wrap items-center gap-2">
          <label className="flex items-center gap-2 text-caption text-muted">
            <Switch
              checked={onlyFailed}
              onChange={setOnlyFailed}
              label={t("tasks.eventSearchOnlyFailed")}
            />
            {t("tasks.eventSearchOnlyFailed")}
          </label>
          <Button
            size="sm"
            variant="secondary"
            className="ml-auto"
            loading={exporting}
            loadingLabel={t("tasks.eventSearchExporting")}
            disabled={!result || result.total === 0 || exporting || loading}
            onClick={() => void exportCsv()}
          >
            {t("tasks.eventSearchExport")}
          </Button>
        </div>

        <div className="mt-3 flex min-h-5 items-center">
          <span
            role="status"
            aria-live="polite"
            aria-atomic="true"
            className={cx("min-w-0 text-caption", phase === "error" ? "text-rec" : "text-muted")}
          >
            {statusText}
          </span>
        </div>

        {/* 固定结果区高度，加载、失败和结果切换时弹窗不抽高；状态文案只在上面播报一次。 */}
        <div
          className="mt-2 h-[42vh] max-h-[420px] min-h-[200px] overflow-auto rounded-panel border border-line bg-surface"
          aria-busy={phase === "loading" || undefined}
        >
          {phase === "loading" ? (
            <div className="flex h-full items-center justify-center px-4" aria-hidden="true">
              <Loader2 className="h-5 w-5 animate-spin text-faint" strokeWidth={1.75} />
            </div>
          ) : phase === "error" ? (
            <div className="flex h-full items-center justify-center px-4">
              <Button
                size="sm"
                variant="secondary"
                onClick={() => {
                  searchInputRef.current?.focus();
                  void runSearch();
                }}
              >
                {t("common.retry")}
              </Button>
            </div>
          ) : result && result.hits.length > 0 ? (
            <ul className="flex flex-col">
              {result.hits.map((hit) => {
                const language = i18n.resolvedLanguage ?? i18n.language;
                const tr = taskMessageTranslator(t);
                const isFailureHit = hit.state === "failed" || hit.state === "interrupted";
                const failure = isFailureHit
                  ? formatTaskFailureDisplay(
                      hit.message || null,
                      { taskKind: hit.kind, retryAllowed: false, surface: "event" },
                      tr,
                      language,
                    )
                  : null;
                const stageText = stageLabel(t, hit.stage);
                const stateText = stateLabel(t, hit.state);
                const stageStateText =
                  stageText === stateText ? stateText : `${stageText} · ${stateText}`;
                const formattedTime = formatTime(hit.at);
                const message = !failure && hit.message
                  ? formatTaskMessage(hit.message, tr, language)
                  : null;
                const showRaw = Boolean(
                  failure?.diagnostic && failure.diagnostic !== failure.summary,
                );
                const hitTitle = failure
                  ? showRaw
                    ? `${failure.summary} · ${failure.diagnostic}`
                    : failure.summary
                  : message?.text ?? undefined;
                const label = hitLabel(hit);
                const ariaSummary = failure ? failure.summary : stageStateText;
                return (
                  <li
                    key={hit.id}
                    className="flex items-start gap-2 border-b border-line px-2 py-0.5 last:border-b-0"
                  >
                    <button
                      type="button"
                      onClick={() => locateHit(hit)}
                      aria-label={t("taskDetail.eventLocateAria", {
                        name: label,
                        time: formattedTime,
                        summary: ariaSummary,
                      })}
                      className="focus-ring min-w-0 flex-1 rounded-card px-1.5 py-2 text-left transition-colors hover:bg-raised/50"
                    >
                      <span className="flex items-start gap-3">
                        <span className="w-[128px] shrink-0 pt-0.5 font-mono text-meta tabular-nums text-faint">
                          {formattedTime}
                        </span>
                        <span className="min-w-0 flex-1">
                          <span className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 text-caption">
                            <span className="min-w-0 wrap-anywhere text-faint">{platformName(t, hit.platform)}</span>
                            <span className="min-w-0 truncate font-medium text-ink" title={label}>
                              {label}
                            </span>
                            <span className="min-w-0 wrap-anywhere text-meta text-faint">
                              {stageStateText}
                              {hit.percent > 0 && hit.percent < 100 ? ` ${hit.percent}%` : ""}
                            </span>
                          </span>
                          {hit.roomTitle && hit.roomTitle !== hit.hostName ? (
                            <span
                              className="mt-0.5 block truncate text-meta text-muted"
                              title={hit.roomTitle}
                            >
                              {hit.roomTitle}
                            </span>
                          ) : null}
                          <span
                            className="mt-0.5 line-clamp-3 whitespace-pre-line break-words wrap-anywhere text-caption leading-5 text-ink-soft"
                            title={hitTitle}
                          >
                            {failure ? (
                              <>
                                <span className="block">{failure.summary}</span>
                                {showRaw ? (
                                  <span className="mt-0.5 block font-mono text-meta text-faint">
                                    {t("taskDetail.rawDiagnostic", { text: failure.diagnostic ?? "" })}
                                  </span>
                                ) : null}
                              </>
                            ) : message ? (
                              message.lines.map((line, index) => (
                                <span
                                  key={index}
                                  className={cx("block", index > 0 && "mt-0.5 text-muted")}
                                >
                                  {line}
                                </span>
                              ))
                            ) : (
                              "—"
                            )}
                          </span>
                          <span className="mt-0.5 flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-meta text-faint">
                            <span
                              className="min-w-0 truncate"
                              title={hit.runId ?? hit.taskId ?? undefined}
                            >
                              {hit.runId ?? hit.taskId}
                            </span>
                            {hit.roomKey ? (
                              <span className="min-w-0 wrap-anywhere">· {hit.roomKey}</span>
                            ) : null}
                            {!hit.runId ? (
                              <span className="font-sans text-warn">{t("taskDetail.eventNoRun")}</span>
                            ) : null}
                          </span>
                          <span className="mt-1 inline-flex items-center gap-1 text-caption font-medium text-accent-text">
                            {t("taskDetail.eventLocate")}
                            <ChevronRight size={13} strokeWidth={1.9} aria-hidden="true" />
                          </span>
                        </span>
                      </span>
                    </button>
                    {hit.roomId && onOpenFiles ? (
                      <Button
                        size="sm"
                        variant="ghost"
                        className="mt-1 shrink-0"
                        onClick={() => {
                          onOpenChange(false);
                          onOpenFiles(hit.roomId!);
                        }}
                        aria-label={t("taskDetail.eventFilesAria", { name: label })}
                      >
                        {t("tasks.eventSearchFiles")}
                      </Button>
                    ) : null}
                  </li>
                );
              })}
            </ul>
          ) : (
            <div className="flex h-full flex-col items-center justify-center gap-2 px-4 py-6 text-center">
              <p className="text-body text-faint">{t("tasks.eventSearchEmpty")}</p>
              <p className="max-w-[360px] text-caption leading-4 text-faint">
                {t("taskDetail.eventSearchEmptyHint")}
              </p>
              <Button size="sm" variant="secondary" onClick={resetFilters}>
                {t("taskDetail.eventSearchClear")}
              </Button>
            </div>
          )}
        </div>
        <p className="mt-2 text-meta leading-4 text-faint">{t("taskDetail.eventSearchFooter")}</p>
      </DialogContent>
    </Dialog>
  );
}
