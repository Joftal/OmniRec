import { ArrowDown, ChevronDown, ChevronUp, X } from "lucide-react";
import { memo, type ReactNode, useLayoutEffect, useRef, useSyncExternalStore } from "react";
import { useTranslation } from "react-i18next";
import { ScrollArea } from "../../components/arc/scroll-area/scroll-area";
import { useWatchPrefs } from "../../lib/watchPrefs";
import { DanmakuListMessage } from "./DanmakuList";
import { chatBounds, readingStatus, type ChatBox, type createColumnReader, type ReadingPosition } from "./columnChat";
import { atLatest, type DanmakuRow, type LiveDanmaku } from "./liveDanmaku";
import "./column-chat.css";

export type ColumnMessages = {
  live: LiveDanmaku;
  name: string;
  notice: string | null;
  reading: boolean;
  reader: ReturnType<typeof createColumnReader>;
  onRead: (position: ReadingPosition | null) => void;
};

const Row = memo(function Row({ row }: { row: DanmakuRow }) {
  return <li><DanmakuListMessage message={row.message} time={row.time} /></li>;
});

function Feed({ live, onRead, notice }: ColumnMessages) {
  const rows = useSyncExternalStore(live.subscribe, live.getSnapshot);
  const contrast = useWatchPrefs(s => s.chatContrast);
  const feed = useRef<HTMLOListElement>(null);
  useLayoutEffect(() => {
    const node = feed.current;
    if (!node) return;
    // 只在可见消息上拦截上滚。React 的 wheel 监听是被动的。
    const wheel = (event: WheelEvent) => {
      if (event.ctrlKey || event.deltaY >= 0 || Math.abs(event.deltaX) > -event.deltaY) return;
      const item = event.target instanceof Element ? event.target.closest("li") : null;
      if (!item) return;
      event.preventDefault();
      onRead({ id: Number(item.dataset.row), offset: 0, through: live.getSnapshot().at(-1)?.id ?? 0 });
    };
    node.addEventListener("wheel", wheel, { passive: false });
    return () => node.removeEventListener("wheel", wheel);
  }, [live, onRead]);

  return (
    <ol className="column-feed" data-contrast={contrast} ref={feed}>
      {rows.slice(-5).map(row => (
        <li key={row.id} data-row={row.id}
          onPointerDown={event => event.currentTarget.setPointerCapture(event.pointerId)}
          onDoubleClick={() => onRead({ id: row.id, offset: 0, through: rows.at(-1)!.id })}>
          <DanmakuListMessage message={row.message} time={row.time} />
        </li>
      ))}
      {notice && <li role="status">{notice}</li>}
    </ol>
  );
}

export function ColumnOverlay({ messages, box }: { messages: ColumnMessages; box: ChatBox }) {
  const { small, ...bounds } = chatBounds(box);
  if (small && !messages.reading) return null;
  return (
    <div className="column-overlay" style={small ? { inset: "38px 0 54px" } : bounds}>
      {messages.reading ? <History {...messages} inside /> : <Feed {...messages} />}
    </div>
  );
}

type DockProps = ColumnMessages & { avatar: ReactNode; platform?: string; folded: boolean; onFold: () => void };

export function ColumnDock({ avatar, platform, folded, onFold, ...messages }: DockProps) {
  const { t } = useTranslation();
  const label = t(folded ? "watch.columnChat.expand" : "watch.columnChat.fold");
  return (
    <section className="column-dock flex min-h-0 flex-1 flex-col bg-surface">
      <header className="flex h-10 shrink-0 items-center gap-2 border-b border-line px-3 text-strong text-ink">
        {avatar}
        <span className="min-w-0 flex-1 truncate" title={messages.name}>{messages.name}</span>
        {platform && <span className="shrink-0 text-caption text-muted">{platform}</span>}
        <button type="button" className="focus-ring rounded-ctl p-1.5 text-muted hover:bg-raised"
          onClick={onFold} aria-label={label} title={label} aria-expanded={!folded}>
          {folded ? <ChevronUp size={16} /> : <ChevronDown size={16} />}
        </button>
      </header>
      {!folded && <History {...messages} inside={false} />}
    </section>
  );
}

function History({ live, name, notice, reader, onRead, inside }: ColumnMessages & { inside: boolean }) {
  const { t } = useTranslation();
  const latest = useSyncExternalStore(live.subscribe, live.getSnapshot);
  const reading = useSyncExternalStore(reader.subscribe, reader.getPosition);
  const { unread, expired, index, visible: rows } = readingStatus(latest, reading);
  const viewport = useRef<HTMLDivElement>(null);
  const list = useRef<HTMLOListElement>(null);
  const restored = useRef<number | null>(null);
  const label = t("watch.columnChat.title", { room: name });

  // 记录序号和偏移，跨菜单、换源、换布局不保存已卸载的 DOM 节点。
  useLayoutEffect(() => {
    const node = viewport.current, content = list.current;
    if (!node || !content) return;
    const align = () => {
      const item = content.children[index];
      if (reading && item) {
        node.scrollTop += item.getBoundingClientRect().top - node.getBoundingClientRect().top -
          (expired ? 0 : reading.offset);
      } else node.scrollTop = node.scrollHeight;
      restored.current = node.scrollTop;
    };
    align();
    const observer = new ResizeObserver(align);
    observer.observe(node);
    observer.observe(content);
    return () => observer.disconnect();
  }, [rows, reading, index, expired]);
  useLayoutEffect(() => {
    if (inside && (!document.activeElement || document.activeElement === document.body ||
      viewport.current?.closest("[data-watch-cell]")?.contains(document.activeElement)) && !document.querySelector('[role="dialog"], [role="menu"]')) {
      viewport.current?.focus({ preventScroll: true });
    }
  }, [inside]);

  const manual = (node: HTMLElement) => restored.current === null || Math.abs(node.scrollTop - restored.current) >= 0.5;
  return (
    <aside aria-label={label} className={inside ? "column-history" : "relative flex min-h-0 flex-1 flex-col"}>
      {inside && (
        <header className="flex shrink-0 items-center gap-2 border-b border-white/15 py-1 pl-3 pr-1 text-caption">
          <span className="flex-1 truncate">{name}</span>
          <button type="button" className="focus-ring rounded-ctl p-1.5 hover:bg-white/15"
            data-column-close aria-label={t("watch.columnChat.exit")} onClick={() => onRead(null)}>
            <X size={16} />
          </button>
        </header>
      )}
      {(notice || expired) && <div role="status" className="px-3 py-1 text-meta opacity-80">
        {expired ? t("watch.columnChat.recent") : notice}
      </div>}
      <ScrollArea className="min-h-0 flex-1" label={label} viewportRef={viewport}
        viewportClassName="[overflow-anchor:none] overscroll-contain"
        scrollbars={manual}
        onScroll={({ currentTarget: node }) => {
          if (!manual(node) || !list.current) return;
          restored.current = node.scrollTop;
          if (atLatest(node)) {
            if (reading) onRead(null);
            return;
          }
          const top = node.getBoundingClientRect().top;
          const items = Array.from(list.current.children);
          const i = items.findIndex(child => child.getBoundingClientRect().bottom > top);
          if (i >= 0 && rows[i]) onRead({
            id: rows[i].id,
            offset: items[i].getBoundingClientRect().top - top,
            // 空历史进入的锚点 through 为 0，首次手动滚动时改用当前最新序号作为基线。
            through: expired || !reading?.through ? latest.at(-1)!.id : reading.through,
          });
        }}>
        <ol ref={list} className="select-text space-y-0.5 p-1.5 [-webkit-user-select:text]">
          {rows.map(row => <Row key={row.id} row={row} />)}
        </ol>
        {!rows.length && !notice && <div className="p-2 text-center text-caption opacity-70">{t("watch.danmakuList.empty")}</div>}
      </ScrollArea>
      {reading && (
        <button type="button" className="column-latest focus-ring flex shrink-0 items-center justify-center gap-1 bg-accent-soft py-1.5 text-caption text-accent-text"
          onClick={() => onRead(null)}>
          <ArrowDown size={14} aria-hidden />
          {unread ? t("watch.danmakuList.unread", { n: unread > 999 ? "999+" : unread }) : t("watch.danmakuList.latest")}
        </button>
      )}
    </aside>
  );
}
