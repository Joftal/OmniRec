import { Fragment, memo, type ReactNode, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { ArrowDown, Crown, Gift, MessageSquareText, PanelRightClose, Star } from "lucide-react";
import { useTranslation } from "react-i18next";
import { ScrollArea } from "../../components/arc/scroll-area/scroll-area";
import { cx } from "../../components/ui/Controls";
import type { DanmakuEmote } from "../../lib/bindings/DanmakuEmote";
import { usePlatformImage } from "../../lib/platformImage";
import { emoteFallbackText, segmentsOf } from "./danmakuSegments";
import { atLatest, createReadingAnchor, type DanmakuRow, type LiveDanmaku } from "./liveDanmaku";

function Emote({ emote }: { emote: DanmakuEmote }) {
  const { t } = useTranslation();
  const src = usePlatformImage("bilibili", emote.url);
  const [failed, setFailed] = useState<string | null>(null);
  const alt = emote.alt.trim() ? emoteFallbackText(emote) : t("watch.danmakuList.emote");
  if (!src || src === failed) return alt;
  return (
    <img
      src={src}
      alt={alt}
      loading="lazy"
      referrerPolicy="no-referrer"
      onError={() => setFailed(src)}
      className={cx("inline-block object-contain align-middle", emote.large ? "h-8 w-8" : "h-5 w-5")}
    />
  );
}

export function DanmakuBody({ message, renderText, tone = "text-accent-text" }: {
  message: DanmakuRow["message"];
  renderText?: (text: string) => ReactNode;
  tone?: string;
}) {
  const { t } = useTranslation();
  const special = message.kind === "gift"
    ? { Icon: Gift, label: t("settings.danmakuGift") }
    : message.kind === "guard"
      ? { Icon: Crown, label: t("settings.danmakuGuard") }
      : message.kind === "super_chat"
        ? { Icon: Star, label: t("settings.danmakuSuperChat") }
        : null;
  const segments = segmentsOf(message);
  return (
    <>
      {special && (
        <span className={cx("mr-1.5 inline-flex items-center gap-1 align-middle text-caption font-medium", tone)}>
          <special.Icon size={13} aria-hidden />
          {special.label}
        </span>
      )}
      {segments.map((segment, i) => {
        if (segment.kind === "emote") return <Emote key={i} emote={segment.emote} />;
        const text = renderText ? renderText(segment.text) : segment.text;
        return special && message.user && i === 0
          ? <bdi key={i} className={cx("font-medium", tone)}>{text}</bdi>
          : <Fragment key={i}>{text}</Fragment>;
      })}
    </>
  );
}

const MessageRow = memo(function MessageRow({ row }: { row: DanmakuRow }) {
  const { t } = useTranslation();
  const { message, time } = row;
  return (
    <li className={cx(
      "flex items-baseline gap-2.5 rounded-ctl px-2 py-1.5 leading-5",
      message.kind === "super_chat" ? "bg-accent-soft" : "hover:bg-raised",
    )}>
      <time className="shrink-0 text-meta tabular-nums text-muted" title={t("watch.danmakuList.received")}>
        {time}
      </time>
      <span className="min-w-0 flex-1 whitespace-pre-wrap text-strong text-ink [overflow-wrap:anywhere]">
        <DanmakuBody message={message} />
      </span>
    </li>
  );
});

type Props = {
  live: LiveDanmaku;
  compact: boolean;
  notice: string | null;
  onClose: () => void;
};

export default function DanmakuList({ live, compact, notice, onClose }: Props) {
  const { t } = useTranslation();
  const viewport = useRef<HTMLDivElement>(null);
  const content = useRef<HTMLOListElement>(null);
  const latest = useSyncExternalStore(live.subscribe, live.getSnapshot);
  // 上翻时固定当前快照，即使热闹房间淘汰了旧行也不移动阅读位置。
  const [reading, setReading] = useState<readonly DanmakuRow[] | null>(null);
  const [anchor] = useState(createReadingAnchor);
  const rows = reading ?? latest;
  const unread = (latest.at(-1)?.id ?? 0) - (rows.at(-1)?.id ?? 0);

  useLayoutEffect(() => {
    const node = viewport.current;
    const list = content.current;
    if (!node || !list) return;
    const sync = () => {
      if (reading) anchor.restore(node);
      else {
        anchor.reset();
        node.scrollTop = node.scrollHeight;
      }
    };
    sync();
    const observer = new ResizeObserver(sync);
    observer.observe(node);
    observer.observe(list);
    return () => observer.disconnect();
  }, [reading, anchor]);

  useLayoutEffect(() => {
    const node = viewport.current;
    if (node && !reading) node.scrollTop = node.scrollHeight;
  }, [rows, reading]);

  return (
    <aside
      id="watch-danmaku-list"
      aria-label={t("watch.danmakuList.title")}
      className={cx(
        "relative flex h-full w-[clamp(270px,23vw,360px)] shrink-0 flex-col overflow-hidden border-line bg-surface",
        compact ? "border-l" : "ml-2 rounded-card border",
      )}
    >
      <header className="flex shrink-0 items-center gap-2 border-b border-line py-2 pl-4 pr-2">
        <MessageSquareText size={16} className="text-accent-text" aria-hidden />
        <h2 className="flex-1 whitespace-nowrap text-strong font-semibold text-ink">{t("watch.danmakuList.title")}</h2>
        {reading && (
          <button
            type="button"
            className="focus-ring flex h-7 items-center gap-1 whitespace-nowrap rounded-ctl bg-accent-soft px-2 text-caption font-medium text-accent-text hover:bg-accent-line"
            onClick={() => {
              setReading(null);
              viewport.current?.focus({ preventScroll: true });
            }}
          >
            <ArrowDown size={14} aria-hidden />
            {unread > 0 ? t("watch.danmakuList.unread", { n: unread > 999 ? "999+" : unread }) : t("watch.danmakuList.latest")}
          </button>
        )}
        <button
          type="button"
          title={t("watch.danmakuList.close")}
          aria-label={t("watch.danmakuList.close")}
          onClick={onClose}
          className="focus-ring flex h-7 w-7 items-center justify-center rounded-ctl text-muted transition-colors hover:bg-raised hover:text-ink"
        >
          <PanelRightClose size={16} aria-hidden />
        </button>
      </header>
      {notice && (
        <div role="status" className="shrink-0 border-b border-line bg-raised px-4 py-2 text-caption leading-5 text-muted">
          {notice}
        </div>
      )}
      <ScrollArea
        className="min-h-0 flex-1"
        label={t("watch.danmakuList.title")}
        viewportClassName="[overflow-anchor:none] overscroll-contain"
        viewportRef={viewport}
        scrollbars={(node) => !atLatest(node) && !anchor.isRestored(node)}
        fade={10}
        onScroll={({ currentTarget }) => {
          if (anchor.isRestored(currentTarget)) return;
          if (atLatest(currentTarget)) setReading(null);
          else if (content.current) {
            anchor.remember(currentTarget, content.current);
            if (!reading) setReading(rows);
          }
        }}
      >
        <ol ref={content} className="select-text space-y-0.5 p-2 [-webkit-user-select:text]">
          {rows.map((row) => <MessageRow key={row.id} row={row} />)}
        </ol>
        {!rows.length && !notice && (
          <div className="pointer-events-none absolute inset-0 flex flex-col items-center justify-center gap-2 text-caption text-muted">
            <MessageSquareText size={24} className="text-faint" aria-hidden />
            {t("watch.danmakuList.empty")}
          </div>
        )}
      </ScrollArea>
    </aside>
  );
}
