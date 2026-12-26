import {
  Fragment, memo, useCallback, useEffect, useImperativeHandle, useLayoutEffect, useMemo, useRef, useState, type Ref,
} from "react";
import { ArrowDown, ChevronDown, ChevronLeft, ChevronRight, ChevronUp, MessageSquareText, PanelRightClose, Search, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { ScrollArea } from "../../components/arc/scroll-area/scroll-area";
import { cx } from "../../components/ui/Controls";
import type { ReplayChatPage } from "../../lib/bindings/ReplayChatPage";
import { mediaBeginDanmakuSearch, mediaDanmaku, mediaEndDanmakuSearch, mediaSearchDanmaku, type DanmakuMessage, type PlaybackVariant } from "../../lib/ipc";
import { DanmakuListMessage } from "../watch/DanmakuList";
import { atLatest, createReadingAnchor } from "../watch/liveDanmaku";
import { createReplaySearch, FOLLOW_LIMIT, matchPieces, REPLAY_PAGE, replayCursor, replayPageOffset, replayTime, searchStep } from "./replayChat";

type Jump = (id: string, offsetMs: number) => void;
export type ReplayChatHandle = { focus: () => void; clear: () => boolean };
type Props = {
  groupId: string;
  sessionId: string;
  variant: PlaybackVariant;
  clipIndex: number;
  visible: boolean;
  position: number;
  playing: boolean;
  revision: number;
  trackSource: string | null;
  switching: boolean;
  track: DanmakuMessage[] | null;
  hasTrack: boolean;
  from: number;
  failed: boolean;
  retry: () => void;
  jump: Jump;
  close: () => void;
};

const control = "focus-ring inline-flex h-7 shrink-0 items-center justify-center gap-1 rounded-ctl px-1.5 text-caption text-white/70 hover:bg-white/10 hover:text-white disabled:opacity-30";
const empty = "px-4 py-8 text-center text-caption leading-5 text-white/55";
const blank: DanmakuMessage[] = [];

const ReplayRow = memo(function ReplayRow({ message, clipIndex, selected, word, activate, index }: {
  message: DanmakuMessage;
  clipIndex: number;
  selected: boolean;
  word: string;
  index: number;
  activate: (index: number) => void;
}) {
  const { t } = useTranslation();
  const time = replayTime(message.offsetMs);
  const start = useRef<[number, number] | null>(null);
  return (
    <li>
      <div
        role="button"
        tabIndex={0}
        title={t("media.chat.jump", { n: clipIndex + 1, time })}
        aria-current={selected || undefined}
        className="focus-ring cursor-pointer select-text rounded-ctl [-webkit-user-select:text]"
        onPointerDown={(e) => { start.current = [e.clientX, e.clientY]; }}
        onClick={(e) => {
          const point = start.current;
          start.current = null;
          const selection = window.getSelection();
          if (e.detail && (
            (point && Math.hypot(e.clientX - point[0], e.clientY - point[1]) > 4)
            || (selection && !selection.isCollapsed && selection.containsNode(e.currentTarget, true))
          )) return;
          activate(index);
        }}
        onKeyDown={(e) => {
          if (e.key !== "Enter" && e.key !== " ") return;
          e.preventDefault();
          if (!e.repeat) activate(index);
        }}
      >
        <DanmakuListMessage
          message={message}
          time={time}
          replay
          selected={selected}
          renderText={word ? (text, start, length = text.length) => {
            const parts = matchPieces(text, word, typeof start === "number"
              ? { content: message.content, start, length } : start);
            return parts.map((piece, i) => i % 2
              ? <mark key={i} className={cx("rounded-sm", message.kind === "chat"
                ? "bg-accent/15 font-medium text-accent-text" : "bg-accent/30 text-inherit")}>{piece}</mark>
              : piece);
          } : undefined}
        />
      </div>
    </li>
  );
});

type History = { messages: DanmakuMessage[]; end: number; from: number; older?: boolean };

// 上翻时冻结当前窗，换窗不挪走正在读的行。更早的消息按需向前翻，每次只保留一个窗。
function Timeline({ track, from, position, hasTrack, sessionId, variant, clipIndex, failed, retry, jump, visible }: Props) {
  const { t } = useTranslation();
  const messages = track ?? blank;
  const end = replayCursor(messages, position);
  const [history, setHistory] = useState<History | null>(null);
  const [loading, setLoading] = useState(false);
  const [readError, setReadError] = useState(false);
  const viewport = useRef<HTMLDivElement>(null);
  const content = useRef<HTMLOListElement>(null);
  const [anchor] = useState(createReadingAnchor);
  const request = useRef(0);
  useLayoutEffect(() => () => { ++request.current; }, []);
  const page = history ?? { messages, end, from };
  const start = Math.max(0, page.end - FOLLOW_LIMIT);
  const rows = useMemo(() => page.messages.slice(start, page.end), [page.messages, start, page.end]);
  const follow = useCallback(() => {
    ++request.current;
    setHistory(null);
    setReadError(false);
    setLoading(false);
    anchor.reset();
  }, [anchor]);
  const activate = useCallback((index: number) => {
    const message = rows[index];
    if (!message) return;
    follow();
    jump(sessionId, message.offsetMs);
  }, [follow, rows, jump, sessionId]);
  const earlier = async () => {
    if (loading) return;
    const seq = ++request.current;
    setReadError(false);
    if (start > 0) {
      anchor.reset();
      setHistory({ ...page, end: start, older: true });
      return;
    }
    setHistory(page);
    setLoading(true);
    try {
      const to = page.from - 1;
      const before = Math.max(0, to - 120_000);
      const older = await mediaDanmaku(sessionId, before, to, variant);
      if (seq !== request.current) return;
      anchor.reset();
      setHistory({ messages: older, end: older.length, from: before, older: true });
    } catch {
      if (seq === request.current) setReadError(true);
    } finally {
      if (seq === request.current) setLoading(false);
    }
  };

  useLayoutEffect(() => {
    const node = viewport.current;
    const list = content.current;
    if (!node || !list || !visible) return;
    const sync = () => {
      if (!history) node.scrollTop = node.scrollHeight;
      else anchor.restore(node);
    };
    sync();
    const observer = new ResizeObserver(sync);
    observer.observe(node);
    observer.observe(list);
    return () => observer.disconnect();
  }, [history, anchor, rows, visible, hasTrack, failed]);

  if (!hasTrack) return <div className={empty}>{t("media.chat.noTrack")}</div>;
  if (failed && !history) return (
    <div className={empty} role="status">
      {t("media.chat.failed")} <button type="button" className={control} onClick={retry}>{t("common.retry")}</button>
    </div>
  );
  return (
    <>
      {history && (
        <button type="button" className={cx(control, "mx-3 mt-2 bg-accent/10 text-accent-text")} onClick={follow}>
          <ArrowDown size={14} />{t("media.chat.follow")}
        </button>
      )}
      <ScrollArea
        className="min-h-0 flex-1"
        label={t("media.chat.title")}
        fade={8}
        viewportRef={viewport}
        viewportClassName="[overflow-anchor:none] overscroll-contain"
        scrollbars={(node) => !atLatest(node) && !anchor.isRestored(node)}
        onScroll={({ currentTarget: node }) => {
          if (!visible || !node.clientHeight || anchor.isRestored(node)) return;
          if (atLatest(node)) {
            if (history && !loading && !history.older) follow();
          } else if (content.current && !loading) {
            anchor.remember(node, content.current);
            if (!history) setHistory(page);
          }
        }}
      >
        {(history || track) && (page.from > 0 || start > 0) && (
          <div className="mt-2 text-center">
            <button type="button" className={control} disabled={loading} onClick={() => void earlier()}>
              {loading ? t("common.loading") : readError ? t("common.retry") : t("media.chat.earlier")}
            </button>
          </div>
        )}
        <ol ref={content} className="space-y-0.5 p-2">
          {rows.map((message, i) => (
            <ReplayRow
              key={page.from + ":" + (start + i)}
              message={message}
              clipIndex={clipIndex}
              word=""
              selected={!history && i === rows.length - 1 && position - message.offsetMs < 1000}
              index={i}
              activate={activate}
            />
          ))}
        </ol>
        {!rows.length && <p className={empty}>{track ? t("media.chat.notYet") : t("common.loading")}</p>}
      </ScrollArea>
    </>
  );
}

type SearchHandle = { step: (direction: -1 | 1) => void };
function Results({ groupId, sessionId, variant, word, jump, ref, scope, visible, timelineKey, switching }: {
  groupId: string;
  sessionId: string | null;
  variant: PlaybackVariant;
  word: string;
  jump: Jump;
  ref: Ref<SearchHandle>;
  scope: React.ReactNode;
  timelineKey: string;
  switching: boolean;
  visible: boolean;
}) {
  const { t } = useTranslation();
  const [page, setPage] = useState<ReplayChatPage | null>(null);
  const [search] = useState(() => createReplaySearch(mediaBeginDanmakuSearch, mediaEndDanmakuSearch));
  useLayoutEffect(() => () => search.dispose(), [search]);
  const [error, setError] = useState(false);
  const [offset, setOffset] = useState(0);
  const [attempt, setAttempt] = useState(0);
  const [index, setIndex] = useState(-1);
  // 同场换段保留查询和选中行，但先前按下的 Enter 不能在新片段上执行。
  const pending = useRef<number | "first" | "last" | null>(null);
  useLayoutEffect(() => {
    pending.current = null;
  }, [timelineKey, visible, switching]);
  const viewport = useRef<HTMLDivElement>(null);
  const total = page?.total ?? 0;
  const changePage = useCallback((next: number, target: number | null = null) => {
    setPage(null);
    pending.current = target;
    setOffset(next);
    setIndex(-1);
  }, []);
  useLayoutEffect(() => {
    let cancelled = false;
    const timer = window.setTimeout(() => {
      void search.acquire()
        .then(async (request) => {
          if (cancelled) return;
          const result = await mediaSearchDanmaku(request, groupId, sessionId, word, offset, REPLAY_PAGE, variant);
          if (cancelled) return;
          if (offset > 0 && result.total <= offset) {
            changePage(replayPageOffset(result.total - 1));
            return;
          }
          setPage(result);
        })
        .catch(() => {
          if (!cancelled) {
            pending.current = null;
            setError(true);
          }
        });
    }, !offset && !attempt ? 200 : 0);
    return () => { cancelled = true; window.clearTimeout(timer); };
    // 查询词和范围由父级的 key 隔离，翻页时只请求目标页。
  }, [word, groupId, sessionId, variant, offset, attempt, changePage, search]);

  const select = useCallback((target: number) => {
    const hit = page?.hits[target - offset];
    if (!hit) return;
    setIndex(target);
    jump(hit.sessionId, hit.message.offsetMs);
  }, [jump, page, offset]);
  const step = (direction: -1 | 1) => {
    if (!page && !error && pending.current === null) {
      pending.current = direction === 1 ? "first" : "last";
      return;
    }
    const next = searchStep(index, direction, total, offset);
    if (next === null) return;
    if (replayPageOffset(next) !== offset) changePage(replayPageOffset(next), next);
    else select(next);
  };
  useImperativeHandle(ref, () => ({ step }));
  useEffect(() => {
    const target = pending.current;
    if (target === null || !visible || !page) return;
    pending.current = null;
    const next = typeof target === "number" ? target : searchStep(-1, target === "first" ? 1 : -1, total, offset);
    if (next === null || next < 0 || next >= total) return;
    if (replayPageOffset(next) !== offset) changePage(replayPageOffset(next), next);
    else select(next);
  }, [page, visible, total, offset, changePage, select]);
  useLayoutEffect(() => {
    if (!visible || index < 0) return;
    viewport.current?.querySelector('[aria-current="true"]')?.scrollIntoView({ block: "nearest" });
  }, [index, visible]);
  const retry = () => { setError(false); setPage(null); setAttempt((n) => n + 1); };
  return (
    <>
      <div className="flex shrink-0 items-center gap-1 border-b border-white/10 px-2 py-1.5 text-caption">
        {scope}
        <span role="status" className="min-w-0 flex-1 truncate text-right tabular-nums text-white/60">
          {page && (index >= 0 ? (index + 1) + " / " + total : t("media.chat.count", { n: total }))}
        </span>
        {([-1, 1] as const).map((d) => (
          <button key={d} type="button" className={control} disabled={searchStep(index, d, total, offset) === null}
            title={d < 0 ? t("media.chat.prev") : t("media.chat.next")} onClick={() => step(d)}>
            {d < 0 ? <ChevronUp size={15}/> : <ChevronDown size={15}/>}
          </button>
        ))}
      </div>
      {(error || !!page?.failedClips) && (
        <div className="px-3 py-1 text-caption text-player-warning" role="status">
          {error ? t("media.chat.failed") : t("media.chat.partial", { n: page?.failedClips })}
          <button type="button" className={control} onClick={retry}>{t("common.retry")}</button>
        </div>
      )}
      {!error && !page && <div className={empty} role="status">{t("common.loading")}</div>}
      {page && !total && !page.failedClips && <div className={empty} role="status">{t("media.chat.noMatches")}</div>}
      {page && total > 0 && (
        <ScrollArea key={offset} className="min-h-0 flex-1" label={t("media.chat.title")}
          viewportRef={viewport} viewportClassName="overscroll-contain" fade={8} scrollbars={() => true}>
          <ol className="space-y-0.5 p-2">
            {page.hits.map(({ sessionId: id, message, clipIndex }, i) => (
              <Fragment key={offset + i}>
                {!sessionId && id !== page.hits[i - 1]?.sessionId && (
                  <li className="flex items-center gap-2 px-2 py-1.5 text-caption text-white/65">
                    {t("media.clipIndex", { n: clipIndex + 1 })}<span className="h-px flex-1 bg-white/10"/>
                  </li>
                )}
                <ReplayRow message={message} clipIndex={clipIndex} word={word} selected={index === offset + i}
                  index={offset + i} activate={select} />
              </Fragment>
            ))}
          </ol>
        </ScrollArea>
      )}
      {total > REPLAY_PAGE && (
        <div className="flex shrink-0 items-center justify-center gap-2 border-t border-white/10 py-1 text-meta text-white/70">
          <button type="button" className={control} title={t("media.chat.prevPage")} disabled={!offset}
            onClick={() => changePage(offset - REPLAY_PAGE)}><ChevronLeft size={14}/></button>
          {offset / REPLAY_PAGE + 1} / {Math.ceil(total / REPLAY_PAGE)}
          <button type="button" className={control} title={t("media.chat.nextPage")} disabled={offset + REPLAY_PAGE >= total}
            onClick={() => changePage(offset + REPLAY_PAGE)}><ChevronRight size={14}/></button>
        </div>
      )}
    </>
  );
}

export default function ReplayDanmakuList({ ref, ...props }: Props & { ref: Ref<ReplayChatHandle> }) {
  // 页面随播放位置更新；保持行激活回调稳定，避免每次进度回传重绘整页消息和表情。
  const jumpRef = useRef(props.jump);
  useLayoutEffect(() => { jumpRef.current = props.jump; }, [props.jump]);
  const jump = useCallback<Jump>((id, ms) => jumpRef.current(id, ms), []);
  const { t } = useTranslation();
  const input = useRef<HTMLInputElement>(null);
  const results = useRef<SearchHandle>(null);
  const [value, setValue] = useState("");
  const [word, setWord] = useState("");
  const [whole, setWhole] = useState(true);
  const composing = useRef(false);
  const scopeId = whole ? null : props.sessionId;
  const timelineKey = JSON.stringify([props.sessionId, props.trackSource, props.revision]);
  const clear = () => {
    if (composing.current) return true;
    if (!value) return false;
    setValue("");
    setWord("");
    input.current?.focus();
    return true;
  };
  useImperativeHandle(ref, () => ({
    focus() { input.current?.focus(); input.current?.select(); },
    clear,
  }));
  // 详情只借用侧栏。保留查询词和范围，卸载消息、观察器和检索句柄，返回时按当前片段重新取数。
  useLayoutEffect(() => {
    if (!props.visible && composing.current) {
      composing.current = false;
      setValue(word);
    }
  }, [props.visible, word]);
  if (!props.visible) return null;
  return (
    <aside data-theme="dark" id="replay-chat" aria-label={t("media.chat.title")}
      className="flex w-[clamp(280px,26vw,344px)] shrink-0 flex-col overflow-hidden border-l border-white/10 bg-player-chrome">
      <header className="flex shrink-0 items-center gap-2 py-2 pl-4 pr-2">
        <MessageSquareText size={16} className="text-accent-text"/>
        <h2 className="flex-1 whitespace-nowrap text-strong font-medium">{t("media.chat.title")}</h2>
        <span className="truncate text-meta tabular-nums text-white/55">
          {props.playing ? t("media.playing") : t("media.chat.paused")} {replayTime(props.position)}
        </span>
        <button type="button" className={control} title={t("watch.danmakuList.close")} onClick={props.close}>
          <PanelRightClose size={16}/>
        </button>
      </header>
      <div className="mx-3 mb-2 flex h-8 shrink-0 items-center gap-1.5 rounded-ctl border border-white/15 bg-white/5 pl-2 pr-1 text-white/55 focus-within:border-accent">
        <Search size={15}/>
        <input type="text" value={value} ref={input} autoComplete="off" spellCheck={false} maxLength={150}
          className="min-w-0 flex-1 select-text bg-transparent text-body text-white outline-none placeholder:text-white/45"
          aria-label={whole ? t("media.chat.search") : t("media.chat.searchClip")}
          placeholder={whole ? t("media.chat.search") : t("media.chat.searchClip")}
          onCompositionStart={() => { composing.current = true; }}
          onCompositionEnd={(e) => { composing.current = false; setWord(e.currentTarget.value.trim()); }}
          onChange={(e) => {
            setValue(e.target.value);
            if (!composing.current) setWord(e.target.value.trim());
          }}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing || composing.current || e.keyCode === 229) return;
            if (e.key === "Enter") {
              e.preventDefault();
              results.current?.step(e.shiftKey ? -1 : 1);
            }
          }}
        />
        {value ? (
          <button type="button" className={control} title={t("media.chat.clear")} onClick={clear}><X size={14}/></button>
        ) : (
          <kbd className="px-1 font-sans text-meta">{/Mac/.test(navigator.platform) ? "⌘ F" : "Ctrl F"}</kbd>
        )}
      </div>
      {word ? (
        <Results key={JSON.stringify([props.groupId, scopeId, word, props.variant])} variant={props.variant} ref={results} word={word}
          timelineKey={timelineKey} switching={props.switching}
          groupId={props.groupId} sessionId={scopeId} jump={jump} visible={props.visible}
          scope={([true, false] as const).map((all) => (
            <button type="button" key={String(all)} aria-pressed={whole === all} onClick={() => setWhole(all)}
              className={cx(control, whole === all && "bg-white/10 text-white")}>
              {all ? t("media.chat.whole") : t("media.chat.clip")}
            </button>
          ))}
        />
      ) : (
        <Timeline key={timelineKey} {...props} jump={jump}/>
      )}
    </aside>
  );
}
