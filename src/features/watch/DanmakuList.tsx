import { Fragment, memo, type ReactNode, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { ArrowDown, Crown, Gift, MessageSquareText, PanelRightClose, Star } from "lucide-react";
import { useTranslation } from "react-i18next";
import { ScrollArea } from "../../components/arc/scroll-area/scroll-area";
import { cx } from "../../components/ui/Controls";
import { listGift, listSuperChat } from "./danmakuListText";
import "./danmaku-list.css";
import type { DanmakuMessage } from "../../lib/bindings/DanmakuMessage";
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

type RenderText = (text: string, start?: number | "sc", length?: number) => ReactNode;

function body(message: DanmakuMessage, renderText: RenderText) {
  return segmentsOf(message).map((segment, i) => segment.kind === "emote"
    ? <Emote key={i} emote={segment.emote} />
    : <Fragment key={i}>{renderText(segment.text)}</Fragment>);
}

const plainText: RenderText = (text) => text;

// 直播、回放时间线和搜索命中共用一份消息。选择、定位和键盘交互留在回放行上。
export function DanmakuListMessage({ message, time, replay = false, selected = false, renderText = plainText }: {
  message: DanmakuMessage;
  time: string;
  replay?: boolean;
  selected?: boolean;
  renderText?: RenderText;
}) {
  const { t } = useTranslation();
  const timestamp = (
    <time className={cx("shrink-0 text-meta tabular-nums",
      selected ? "text-accent-text" : replay ? "text-white/50" : "text-muted")}
      title={replay ? undefined : t("watch.danmakuList.received")}>
      {time}
    </time>
  );
  const guard = message.kind === "guard";
  const gift = guard || message.kind === "gift";
  const user = gift || message.kind === "super_chat" ? message.user?.trim() || t("watch.giftAnonymous") : "";
  // 特殊消息的昵称独立排版，拆分表情时不再让 segmentsOf 添加昵称前缀。
  const specialText = (content: string, start?: number) => message.emotes.length
    ? body({ ...message, user: null, content }, renderText)
    : renderText(content, start);
  const textColor = replay ? "text-white/90" : "text-ink";
  if (message.kind === "super_chat") {
    const { amount, tier, body: content, prefixLength, bodyStart } = listSuperChat(message);
    const label = t("settings.danmakuSuperChat");
    return (
      <div className={cx("dm-sc rounded-ctl text-strong", textColor)} data-tier={tier}>
        <div className={cx("dm-sc-meta flex items-baseline gap-x-2 gap-y-0.5 leading-5",
          Array.from(user).length > 8 && "dm-sc-long")}>
          <div className="dm-sc-details flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5">
            {timestamp}
            <span className="dm-sc-tag inline-flex shrink-0 items-center gap-1 text-caption font-bold" title={label}>
              <Star size={12} fill="currentColor" strokeWidth={1.6} aria-hidden />
              <span className="sr-only">{label}</span><span aria-hidden>{renderText("SC", "sc")}</span>
            </span>
            <bdi className="dm-sc-user min-w-0 font-semibold [overflow-wrap:anywhere]">{renderText(user)}</bdi>
          </div>
          {amount !== null && (
            <strong className="dm-sc-amount ml-auto shrink-0 whitespace-nowrap font-bold tabular-nums">
              {renderText(`¥${amount}`, 0, prefixLength)}
            </strong>
          )}
        </div>
        {(content || message.emotes.length > 0) && (
          <div className="dm-sc-body whitespace-pre-wrap [overflow-wrap:anywhere]">{specialText(content, bodyStart)}</div>
        )}
      </div>
    );
  }

  const Icon = guard ? Crown : Gift;
  const parts = gift ? listGift(message.content) : null;
  return (
    <div className={cx("flex items-baseline gap-2.5 rounded-ctl px-2 py-1.5 leading-5",
      selected ? "bg-accent/15" : replay ? "hover:bg-white/[0.06]" : "hover:bg-raised",
      gift && (guard ? "dm-guard" : "dm-gift"))}>
      {timestamp}
      <span className={cx("min-w-0 flex-1 whitespace-pre-wrap text-strong [overflow-wrap:anywhere]", textColor)}>
        {gift ? (
          <>
            <Icon className="dm-gift-icon" size={15} strokeWidth={2.1} role="img"
              aria-label={t(guard ? "settings.danmakuGuard" : "settings.danmakuGift")} />
            <bdi className="font-medium">{renderText(user)}</bdi>
            {parts ? (
              <>
                <span className={cx("mx-1 whitespace-nowrap text-body", replay ? "text-white/60" : "text-muted")}>
                  {renderText(t(guard ? "watch.danmakuList.opened" : "watch.danmakuList.sent"), 0, parts.verbLength)}
                </span>
                <span className="dm-gift-bundle inline-flex max-w-full items-baseline gap-1">
                  <strong className="min-w-0 font-semibold">{specialText(parts.name, parts.nameStart)}</strong>
                  <b className="shrink-0 whitespace-nowrap text-body font-semibold tabular-nums" dir="ltr">
                    {renderText(`× ${parts.count}`, parts.countStart, parts.countLength)}
                  </b>
                </span>
              </>
            ) : <span className="dm-gift-bundle ml-1">{specialText(message.content)}</span>}
          </>
        ) : body(message, renderText)}
      </span>
    </div>
  );
}

const MessageRow = memo(function MessageRow({ row }: { row: DanmakuRow }) {
  return <li><DanmakuListMessage message={row.message} time={row.time} /></li>;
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
