import { useEffect, useRef, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { cx } from "../../components/ui/Controls";
import { isTauri, mediaChatSummary, mediaExportRawChat, type ChatSummary } from "../../lib/ipc";
import { useNotify } from "../../lib/notify";

type ChatArchiveState =
  | { state: "loading"; whole: boolean }
  | { state: "failed"; whole: boolean }
  | { state: "ready"; whole: boolean; summary: ChatSummary };

function formatBytes(bytes: number): string {
  if (!(bytes > 0)) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return value.toFixed(unit === 0 ? 0 : 1) + " " + units[unit];
}

function formatSpan(ms: number): string {
  if (!(ms > 0)) return "0:00";
  const total = Math.max(1, Math.round(ms / 1000));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor((total % 3600) / 60);
  const seconds = total % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  return hours > 0 ? hours + ":" + pad(minutes) + ":" + pad(seconds) : minutes + ":" + pad(seconds);
}

function SummaryRow({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex items-baseline justify-between gap-3">
      <dt className="min-w-0 break-words text-meta leading-4 text-white/40">{label}</dt>
      <dd className="shrink-0 font-mono text-meta tabular-nums text-white/85">{value}</dd>
    </div>
  );
}

/**
 * 影院详情里的原始弹幕归档区（只读）。
 * 打开播放器后才按需查询本段统计；分段场次可切到整场（whole=true，由后端按完整分组统计，
 * 不依赖列表已加载的片段）。查询与导出都不触碰当前回放版本。
 */
export default function ChatArchive({
  sessionId,
  canWhole,
}: {
  sessionId: string;
  canWhole: boolean;
}) {
  const { t } = useTranslation();
  const notify = useNotify();
  const [wholeSelected, setWholeSelected] = useState(false);
  const whole = canWhole && wholeSelected;
  const [state, setState] = useState<ChatArchiveState>({ state: "loading", whole: false });
  const [exporting, setExporting] = useState(false);
  const seqRef = useRef(0);
  const mountedRef = useRef(true);
  const exportingRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    const seq = ++seqRef.current;
    if (!isTauri()) return;
    setState({ state: "loading", whole });
    void mediaChatSummary(sessionId, whole)
      .then((summary) => {
        if (!mountedRef.current || seqRef.current !== seq) return;
        setState({ state: "ready", whole, summary });
      })
      .catch(() => {
        if (!mountedRef.current || seqRef.current !== seq) return;
        setState({ state: "failed", whole });
      });
  }, [sessionId, whole]);

  const current = state.whole === whole ? state : null;

  const selectScope = (next: boolean) => {
    if (exportingRef.current || next === wholeSelected) return;
    setWholeSelected(next);
  };

  const exportRaw = async () => {
    if (current?.state !== "ready" || current.summary.raw <= 0 || exportingRef.current) return;
    exportingRef.current = true;
    setExporting(true);
    try {
      const path = await mediaExportRawChat(sessionId, whole);
      if (!mountedRef.current) return;
      if (path) notify.success(t("media.chatExportDone", { path }));
    } catch (err) {
      if (mountedRef.current) notify.error(err, t("media.chatExportFailed"));
    } finally {
      exportingRef.current = false;
      if (mountedRef.current) setExporting(false);
    }
  };

  if (!isTauri()) return null;

  let body: ReactNode;
  if (!current || current.state === "loading") {
    body = <p className="text-meta leading-4 text-white/40">{t("media.chatSummaryLoading")}</p>;
  } else if (current.state === "failed") {
    body = (
      <p className="break-words text-meta leading-4 text-player-warning/80">
        {t("media.chatSummaryFailed")}
      </p>
    );
  } else {
    const info = current.summary;
    const unplaced = info.gap + info.uncertain;
    body = (
      <>
        <dl className="space-y-1">
          <SummaryRow
            label={t("media.chatRaw")}
            value={t("media.danmakuTrackCount", { n: info.raw })}
          />
          <SummaryRow
            label={t("media.chatReplay")}
            value={t("media.danmakuTrackCount", { n: info.replay })}
          />
          <SummaryRow
            label={t("media.chatUnplaced")}
            value={t("media.danmakuTrackCount", { n: unplaced })}
          />
        </dl>
        <div className="space-y-1 text-meta leading-4">
          {info.legacy > 0 ? (
            <p className="break-words text-white/55">
              {t("media.chatLegacyIncluded", { legacy: info.legacy })}
            </p>
          ) : null}
          {info.raw > 0 && info.bytes > 0 ? (
            <p className="break-words text-white/40">
              {t("media.chatArchiveBytes", { size: formatBytes(info.bytes) })}
            </p>
          ) : null}
          {info.complete && info.raw > 0 && unplaced === 0 ? (
            <p className="break-words text-white/45">{t("media.chatAllReplay")}</p>
          ) : null}
          {info.gap > 0 ? (
            <p className="break-words text-player-warning/80">
              {t("media.chatGapReason", { n: info.gap })}
            </p>
          ) : null}
          {info.uncertain > 0 ? (
            <p className="break-words text-player-warning/80">
              {t("media.chatUncertainReason", { n: info.uncertain })}
            </p>
          ) : null}
          {info.invalid > 0 ? (
            <p className="break-words text-player-warning/80">
              {t("media.chatInvalid", { n: info.invalid })}
            </p>
          ) : null}
          {info.errors > 0 ? (
            <p className="break-words text-player-warning/80">
              {t("media.chatErrors", { n: info.errors })}
            </p>
          ) : null}
          {info.interruptedMs > 0 ? (
            <p className="break-words text-player-warning/80">
              {t("media.chatInterrupted", { duration: formatSpan(info.interruptedMs) })}
            </p>
          ) : null}
          {!info.complete && (info.errors > 0 || info.invalid > 0) ? (
            <p className="break-words text-player-warning/80">{t("media.chatIncomplete")}</p>
          ) : null}
          {info.uncertain > 0 ? (
            <p className="break-words text-player-warning/80">{t("media.chatUnmapped")}</p>
          ) : null}
          {info.oldClips > 0 ? (
            <p className="break-words text-white/55">
              {t("media.chatOldClips", { n: info.oldClips })}
            </p>
          ) : null}
          {info.raw > 0 && info.legacy > 0 ? (
            <p className="break-words text-white/55">{t("media.chatMixed")}</p>
          ) : null}
          {info.raw === 0 && info.legacy > 0 ? (
            <p className="break-words text-white/55">{t("media.chatLegacyOnly")}</p>
          ) : null}
          {info.raw === 0 && info.legacy === 0 ? (
            <p className="break-words text-white/40">{t("media.chatNoRaw")}</p>
          ) : null}
          {whole ? (
            <p className="break-words text-white/35">{t("media.chatWholeNote")}</p>
          ) : null}
        </div>
        {info.raw > 0 ? (
          <button
            type="button"
            disabled={exporting}
            aria-busy={exporting}
            onClick={() => void exportRaw()}
            className="focus-ring flex h-8 w-full items-center justify-center rounded-ctl border border-white/10 bg-white/[0.04] px-2 text-caption text-white/75 transition-colors hover:bg-white/10 hover:text-white disabled:cursor-not-allowed disabled:opacity-50"
          >
            {exporting ? t("media.chatExporting") : t("media.chatExport")}
          </button>
        ) : null}
      </>
    );
  }

  return (
    <div className="mt-2.5 space-y-2 rounded-card border border-white/10 bg-white/[0.04] p-2.5">
      <div className="flex flex-wrap items-center justify-between gap-x-2 gap-y-1">
        <h4 className="min-w-0 text-meta font-medium leading-4 text-white/60">
          {t("media.chatArchiveTitle")}
        </h4>
        {canWhole ? (
          <div
            role="group"
            aria-label={t("media.chatScopeLabel")}
            className="flex shrink-0 rounded-badge bg-white/[0.06] p-0.5"
          >
            <button
              type="button"
              aria-pressed={!wholeSelected}
              disabled={exporting}
              onClick={() => selectScope(false)}
              className={cx(
                "focus-ring rounded-badge px-1.5 py-0.5 text-meta leading-4 transition-colors disabled:cursor-not-allowed disabled:opacity-50",
                !wholeSelected ? "bg-white/10 text-white" : "text-white/50 hover:text-white/85",
              )}
            >
              {t("media.chatScopeClip")}
            </button>
            <button
              type="button"
              aria-pressed={wholeSelected}
              disabled={exporting}
              title={t("media.chatWholeHint")}
              onClick={() => selectScope(true)}
              className={cx(
                "focus-ring rounded-badge px-1.5 py-0.5 text-meta leading-4 transition-colors disabled:cursor-not-allowed disabled:opacity-50",
                wholeSelected ? "bg-white/10 text-white" : "text-white/50 hover:text-white/85",
              )}
            >
              {t("media.chatScopeWhole")}
            </button>
          </div>
        ) : null}
      </div>
      {body}
    </div>
  );
}
