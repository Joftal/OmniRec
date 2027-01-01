import { useEffect, useMemo, useRef, useState } from "react";
import { SoopSignInDialog } from "../settings/SoopSignIn";
import { useTranslation } from "react-i18next";
import { Dialog, DialogContent } from "../../components/arc/dialog/dialog";
import { Checkbox } from "../../components/arc/checkbox/checkbox";
import { Button, Chip, Segmented, Switch, cx, fieldClass } from "../../components/ui/Controls";
import { PageChip } from "../../components/ui/PageShell";
import InlineAlert from "../../components/ui/InlineAlert";
import { useNotify } from "../../lib/notify";
import {
  bilibiliFollowings,
  bilibiliFollowStatuses,
  credentialsList,
  describeError,
  douyinFollowPage,
  douyinLiveFollows,
  douyinPoolAdd,
  douyuFollowPage,
  huyaFollowPage,
  soopFollowPage,
  soopCancelFollow,
  onAccountRefresh,
  roomsImport,
  type BilibiliFollowStatusBatch,
  type DouyinFollow,
  type DouyinPoolAddResult,
  type FollowingUser,
  type ImportRoomInput,
  type LiveStatus,
  type RoomView,
  type RoomsImportResult,
} from "../../lib/ipc";
import { canTriggerFollowImport, mergeDouyinFollow } from "./douyinFollowMerge";
import { planDouyinImport } from "./importFollowPlan";
import VirtualRows, { byUid } from "../../components/ui/VirtualRows";
import PlatformPreview from "../../components/ui/PlatformPreview";

type Props = {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** 当前监控列表，用来标记「已添加」。 */
  rooms: RoomView[];
  /** 导入完成（含部分失败）后刷新监控列表。 */
  onImported?: () => void | Promise<void>;
};

type Filter = "all" | "live" | "room" | "new" | "existing";
type Phase = "follows" | "status" | "ready" | "partial" | "followError" | "statusError";
type Source = "bilibili" | "douyu" | "douyin" | "huya" | "soop";
type LoadOp = { id: number; source: Source; accountKey: string };

const FILTERS: Filter[] = ["all", "live", "room", "new", "existing"];
const SOURCES: Source[] = ["bilibili", "douyu", "douyin", "huya", "soop"];

function wait(ms: number) {
  return new Promise((resolve) => window.setTimeout(resolve, ms));
}

export function sameFollowIdentity(before: string, after: string): boolean {
  const suffix = /:(ok|expired|suspended)$/;
  return suffix.test(before) && suffix.test(after) && before.replace(suffix, "") === after.replace(suffix, "");
}

/** 当前平台账号身份；同一弹窗内按账号隔离上下文，换账号后旧响应全部作废。 */
async function currentAccountKey(platform: Source): Promise<string> {
  try {
    const list = await credentialsList();
    const item = list.find((entry) => entry.platform === platform);
    if (platform === "soop" && item) return `soop:${item.uid}:${item.status}`;
    if (!item) return `${platform}:none`;
    const id = item.uid || item.accountId;
    const state = item.refreshStatus.outcome === "suspended" ? "suspended" : item.status;
    return id ? `${platform}:${id}:${state}` : `${platform}:unknown`;
  } catch {
    return `${platform}:unknown`;
  }
}

const ERROR_WRAPPER_PREFIX_RE =
  /^(?:网络请求失败[：:]|network request failed:|响应解析失败[：:]|failed to parse the response:|平台返回错误\s*\d+[：:]|platform returned error\s*\d+:)\s*/i;
const ERROR_URL_ARROW_RE = /^(?:https?|rtmps?|wss?):\/\/\S+[ \t]*→[ \t]*([\s\S]*)$/i;
const ERROR_INLINE_URL_RE = /\b(?:https?|rtmps?|wss?):\/\/\S+/gi;
const NON_CURSOR_ERROR_RE =
  /登录态?已?(?:失效|过期)|login(?:\s+has)?\s+expired|\bcookie\b|重新登录|请重新粘贴|未登录|not\s+signed\s+in|鉴权|认证|平台请求过快|秒后重试|请求被限流|限流|rate\s*limit|too many requests|^(?:连接失败|请求超时|读取响应体失败|重定向失败|重定向次数超过上限|跳转地址无效|不支持的请求地址|请求重试状态丢失|跳转需要重放请求体|拒绝跳转|HTTP\s+\d{3}\b)|operation timed out|\btimed out\b|\btimeout\b|error sending request|connection reset|connection refused|dns error|failed to lookup|unexpected eof|broken pipe|error decoding response body|certificate\s+(?:expired|invalid)|invalid\s+url|at line \d+ column \d+|eof while parsing|expected (?:value|ident|`,`|`:`|\{|\[|a string)|invalid (?:type|value|number|escape|unicode)|missing field|duplicate field|unknown variant|unknown field|trailing characters|key must be a string|recursion limit exceeded|响应体超过上限/i;
const CURSOR_REJECTED_RE =
  /\b(?:cursor|max_time|min_time)\b|游标|参数\s*(?:错误|无效|失效)|(?:invalid|expired)\s+param(?:eter)?/i;

function extractErrorDetailBody(message: string): string {
  const withoutPrefix = message.trim().replace(ERROR_WRAPPER_PREFIX_RE, "").trim();
  const arrowMatch = ERROR_URL_ARROW_RE.exec(withoutPrefix);
  if (arrowMatch) return arrowMatch[1].trim();
  return withoutPrefix.replace(ERROR_INLINE_URL_RE, "").trim();
}

/** 抖音游标被平台判定失效时的错误特征；只在剥离 URL 后的正文上判断，避免误触发从头重读。 */
export function isCursorRejected(message: string): boolean {
  const detail = extractErrorDetailBody(message);
  if (!detail) return false;
  if (NON_CURSOR_ERROR_RE.test(detail)) return false;
  return CURSOR_REJECTED_RE.test(detail);
}

/** 把关注池条目转成列表用的直播状态；离线项没有 web_rid，roomId 留空。 */
function douyinStatus(item: DouyinFollow): LiveStatus {
  return {
    uid: item.uid,
    roomId: item.webRid,
    shortId: item.internalRoomId,
    uname: item.uname,
    title: item.title,
    avatarUrl: item.avatarUrl,
    coverUrl: item.coverUrl,
    areaName: item.areaName,
    isLive: item.isLive,
    videoLoop: false,
    startedAt: item.startedAt,
    online: item.online,
  };
}

type FollowLoadKind =
  | "loading_follows"
  | "loading_status"
  | "follow_error_empty"
  | "follow_error_partial"
  | "status_error"
  | "status_pending"
  | "ready";

export type FollowLoadViewState = {
  kind: FollowLoadKind;
  isEmptyFailure: boolean;
  isIncomplete: boolean;
  progressPercent: number;
  progressTone: "accent" | "warn";
};

/** 关注导入进度与失败状态的纯展示归类，区分无数据失败、部分中断、B 站状态查询失败与真正成功。 */
export function followLoadViewState(params: {
  phase: Phase;
  source: Source;
  userCount: number;
  pageDone: number;
  pageTotal: number;
  followErrorMessage: string;
  pendingStatusCount: number;
}): FollowLoadViewState {
  const hasErrorText = params.followErrorMessage.trim().length > 0;
  const clampedPartial =
    params.pageTotal > 0
      ? Math.min(96, Math.max(4, (params.pageDone / params.pageTotal) * 100))
      : 4;

  if (params.phase === "follows") {
    return {
      kind: "loading_follows",
      isEmptyFailure: false,
      isIncomplete: true,
      progressPercent: params.pageTotal > 0 ? Math.max(4, (params.pageDone / params.pageTotal) * 100) : 4,
      progressTone: "accent",
    };
  }
  if (params.phase === "status") {
    return {
      kind: "loading_status",
      isEmptyFailure: false,
      isIncomplete: true,
      progressPercent: 100,
      progressTone: "accent",
    };
  }
  if (params.phase === "followError" || params.phase === "partial") {
    if (params.userCount === 0) {
      return {
        kind: "follow_error_empty",
        isEmptyFailure: true,
        isIncomplete: true,
        progressPercent: 0,
        progressTone: "accent",
      };
    }
    return {
      kind: "follow_error_partial",
      isEmptyFailure: false,
      isIncomplete: true,
      progressPercent: clampedPartial,
      progressTone: "warn",
    };
  }
  if (params.phase === "statusError") {
    return {
      kind: "status_error",
      isEmptyFailure: false,
      isIncomplete: true,
      progressPercent: params.userCount === 0 ? 0 : 50,
      progressTone: "warn",
    };
  }
  if (params.source === "douyin" && hasErrorText) {
    if (params.userCount === 0) {
      return {
        kind: "follow_error_empty",
        isEmptyFailure: true,
        isIncomplete: true,
        progressPercent: 0,
        progressTone: "accent",
      };
    }
    return {
      kind: "follow_error_partial",
      isEmptyFailure: false,
      isIncomplete: true,
      progressPercent: clampedPartial,
      progressTone: "warn",
    };
  }
  if (params.source === "bilibili" && params.pendingStatusCount > 0) {
    return {
      kind: "status_pending",
      isEmptyFailure: false,
      isIncomplete: true,
      progressPercent: params.userCount === 0 ? 0 : 50,
      progressTone: "warn",
    };
  }
  return {
    kind: "ready",
    isEmptyFailure: false,
    isIncomplete: false,
    progressPercent: 100,
    progressTone: "accent",
  };
}

/** 筛选计数展示：失败无数据或状态未取得时用短横，避免误导为 0；真正空列表和已读列表仍显示真实计数。 */
export function followFilterCountText(
  filter: Filter,
  count: number,
  loadState: Pick<FollowLoadViewState, "kind">,
): string {
  if (loadState.kind === "follow_error_empty") return "—";
  if (
    (loadState.kind === "status_error" || loadState.kind === "status_pending") &&
    filter !== "all"
  ) {
    return "—";
  }
  return String(count);
}

function FollowAvatar({ platform, user }: { platform: string; user: FollowingUser }) {
  return (
    <PlatformPreview
      platform={platform}
      url={user.avatarUrl}
      kind="avatar"
      className="h-8 w-8 rounded-full border border-line bg-raised"
      fallback={
        <span className="grid h-full w-full place-items-center text-caption font-medium text-muted">
          {(user.uname || "?").slice(0, 1).toUpperCase()}
        </span>
      }
    />
  );
}

/**
 * 关注导入（B 站 / 斗鱼 / 抖音 / 虎牙 / SOOP）。
 *
 * 同一弹窗、平台和账号内保留已加载页、游标、勾选与导入选项：失败页可续取，
 * B 站只补查失败/因冷却未请求的 UID，抖音游标失效时从头重读并按 UID 去重。
 * 关闭、切平台或换账号立即废弃旧上下文；网络恢复只恢复读取，不自动提交导入。
 */
export default function ImportFollowsDialog({ open, onOpenChange, rooms, onImported }: Props) {
  const { t } = useTranslation();
  const notify = useNotify();

  const [source, setSource] = useState<Source>("bilibili");
  const [phase, setPhase] = useState<Phase>("follows");
  const [showLogin, setShowLogin] = useState(false);
  const [needsLogin, setNeedsLogin] = useState(false);
  const [soopPage, setSoopPage] = useState<Awaited<ReturnType<typeof soopFollowPage>>>();
  const [group, setGroup] = useState("");
  const soopUnknown = useMemo(() => new Set(soopPage?.unknown), [soopPage]);
  const groups = useMemo(() => {
    const entries = Object.entries(soopPage?.groups ?? {});
    const counts = new Map<string, number>();
    for (const [, name] of entries) if (name) counts.set(name, (counts.get(name) ?? 0) + 1);
    return entries.flatMap(([id, name]) => name
      ? [{ id, label: counts.get(name) === 1 ? name : name + " · " + id }] : [])
      .sort((a, b) => a.label.localeCompare(b.label));
  }, [soopPage]);
  const [users, setUsers] = useState<FollowingUser[]>([]);
  const [statuses, setStatuses] = useState<Map<string, LiveStatus>>(new Map());
  const [douyinMeta, setDouyinMeta] = useState<Map<string, DouyinFollow>>(new Map());
  const [total, setTotal] = useState(0);
  const [pageProgress, setPageProgress] = useState({ done: 0, total: 1 });
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [filter, setFilter] = useState<Filter>("all");
  const [query, setQuery] = useState("");
  const [monitor, setMonitor] = useState(true);
  const [autoRecord, setAutoRecord] = useState(false);
  const [importing, setImporting] = useState(false);
  const [result, setResult] = useState<RoomsImportResult | null>(null);
  const [poolResult, setPoolResult] = useState<DouyinPoolAddResult | null>(null);
  const [followErrorMessage, setFollowErrorMessage] = useState("");
  const [pendingUids, setPendingUids] = useState<Set<string>>(new Set());
  const [pendingImport, setPendingImport] = useState<Set<string>>(new Set());
  const [cooldownUntil, setCooldownUntil] = useState(0);
  const [cooldownLeft, setCooldownLeft] = useState(0);
  const [resuming, setResuming] = useState(false);
  const [sessionNonce, setSessionNonce] = useState(0);

  const opRef = useRef<LoadOp | null>(null);
  const opSeq = useRef(0);
  const pooledUids = useRef<Set<string>>(new Set());
  const biliUsers = useRef<Map<string, FollowingUser>>(new Map());
  const biliList = useRef({ nextPage: 1, pages: 1, done: false });
  const pageRef = useRef({ nextPage: 1, pages: 0 });
  const followStatuses = useRef<Map<string, LiveStatus>>(new Map());
  const douyinRef = useRef({
    meta: new Map<string, DouyinFollow>(),
    firstDone: false,
    cursor: null as string | null,
    pages: 0,
    errorText: "",
  });
  const pendingRef = useRef<Set<string>>(new Set());
  const cooldownRef = useRef(0);
  const resumeRef = useRef<(() => Promise<void>) | null>(null);
  const resumingRef = useRef(false);

  // 关闭时复位到 B 站；重新打开、切平台或换账号由下面的 effect 建立全新上下文。
  useEffect(() => {
    if (!open) setSource("bilibili");
  }, [open]);

  useEffect(() => {
    // 作废旧操作：迟到响应因 op 不一致被丢弃，旧勾选/结果/游标不会混入新上下文。
    opRef.current = null;
    resumeRef.current = null;
    resumingRef.current = false;
    pooledUids.current = new Set();
    biliUsers.current = new Map();
    biliList.current = { nextPage: 1, pages: 1, done: false };
    pageRef.current = { nextPage: 1, pages: 0 };
    followStatuses.current = new Map();
    douyinRef.current = { meta: new Map(), firstDone: false, cursor: null, pages: 0, errorText: "" };
    pendingRef.current = new Set();
    cooldownRef.current = 0;
    setPhase("follows");
    setUsers([]);
    setSoopPage(undefined);
    setNeedsLogin(false);
    setShowLogin(false);
    setGroup("");
    setStatuses(new Map());
    setDouyinMeta(new Map());
    setTotal(0);
    setPageProgress({ done: 0, total: 1 });
    setSelected(new Set());
    setFilter("all");
    setQuery("");
    setMonitor(true);
    setAutoRecord(false);
    setImporting(false);
    setResult(null);
    setPoolResult(null);
    setPendingImport(new Set());
    setPendingUids(new Set());
    setCooldownUntil(0);
    setCooldownLeft(0);
    setResuming(false);
    setFollowErrorMessage("");
    if (!open) return;

    const op: LoadOp = { id: (opSeq.current += 1), source, accountKey: "" };
    opRef.current = op;
    const alive = () => opRef.current === op;

    const applyBiliBatch = (uids: string[], batch: BilibiliFollowStatusBatch) => {
      setStatuses((current) => {
        const next = new Map(current);
        for (const item of batch.statuses) next.set(item.uid, item);
        return next;
      });
      // 完整响应中缺失的 UID 走原缺项规则；只把失败/因冷却未请求的 UID 标为待查。
      const returned = new Set(batch.statuses.map((item) => item.uid));
      const incomplete = new Set([...batch.failedUids, ...batch.unrequestedUids]);
      const pending = new Set(pendingRef.current);
      for (const uid of uids) {
        if (returned.has(uid)) pending.delete(uid);
        else if (incomplete.has(uid)) pending.add(uid);
        else pending.delete(uid);
      }
      pendingRef.current = pending;
      setPendingUids(new Set(pending));
      if (batch.cooldown && batch.cooldown > 0) {
        cooldownRef.current = Math.max(cooldownRef.current, Date.now() + batch.cooldown * 1000);
        setCooldownUntil(cooldownRef.current);
      }
    };

    const publishBili = () => setUsers(Array.from(biliUsers.current.values()));

    async function loadBiliList(): Promise<boolean> {
      const ref = biliList.current;
      try {
        while (!ref.done) {
          if (!alive()) return false;
          const page = ref.nextPage;
          setPhase("follows");
          const next = await bilibiliFollowings(page);
          if (!alive()) return false;
          for (const item of next.items) biliUsers.current.set(item.uid, item);
          publishBili();
          const count = next.total || biliUsers.current.size;
          const pages = Math.max(1, Math.ceil(count / (next.pageSize || 50)));
          ref.pages = pages;
          setTotal(count);
          setPageProgress({ done: page, total: pages });
          if (page >= pages) {
            ref.done = true;
            break;
          }
          ref.nextPage = page + 1;
          await wait(180);
        }
        return true;
      } catch (err) {
        if (alive()) {
          // 失败页保留为 nextPage：重试从该页续取，已加载列表与勾选不变。
          setFollowErrorMessage(describeError(err));
          setPhase("followError");
          resumeRef.current = async () => {
            if (await loadBiliList()) await startBiliStatuses();
          };
        }
        return false;
      }
    }

    async function retryBiliStatuses(initial: boolean): Promise<void> {
      if (!alive() || Date.now() < cooldownRef.current) return;
      const uids = initial ? Array.from(biliUsers.current.keys()) : Array.from(pendingRef.current);
      if (uids.length === 0) {
        setPhase("ready");
        return;
      }
      if (initial) setPhase("status");
      setFollowErrorMessage("");
      try {
        const batch = await bilibiliFollowStatuses(uids);
        if (!alive()) return;
        applyBiliBatch(uids, batch);
        setPhase("ready");
        if (pendingRef.current.size > 0) {
          resumeRef.current = () => retryBiliStatuses(false);
        } else {
          resumeRef.current = null;
        }
      } catch (err) {
        if (!alive()) return;
        for (const uid of uids) pendingRef.current.add(uid);
        setPendingUids(new Set(pendingRef.current));
        setFollowErrorMessage(describeError(err));
        setPhase(initial ? "statusError" : "ready");
        resumeRef.current = () => retryBiliStatuses(false);
      }
    }

    async function startBiliStatuses(): Promise<void> {
      await retryBiliStatuses(true);
    }

    async function startBili(): Promise<void> {
      if (await loadBiliList()) await startBiliStatuses();
    }

    const publishDouyin = () => {
      const d = douyinRef.current;
      const items = Array.from(d.meta.values()).map((item) =>
        pooledUids.current.has(item.uid) && !item.inPool ? { ...item, inPool: true } : item,
      );
      for (const item of items) d.meta.set(item.uid, item);
      setDouyinMeta(new Map(items.map((item) => [item.uid, item])));
      setUsers(items.map((item) => ({ uid: item.uid, uname: item.uname, avatarUrl: item.avatarUrl })));
      setStatuses(new Map(items.map((item) => [item.uid, douyinStatus(item)])));
      setTotal(items.length);
    };

    async function loadDouyinPages(restart: boolean): Promise<"ok" | "error" | "stale"> {
      const d = douyinRef.current;
      if (!d.firstDone) return "stale";
      if (restart) {
        // 游标失效：从头重读，仍按 uid 合并去重，勾选是否有效交给有效性复核。
        d.cursor = null;
        d.pages = 0;
        setPageProgress({ done: 0, total: 1 });
      }
      const seen = new Set<string>();
      try {
        for (;;) {
          if (!alive()) return "stale";
          const cursor = d.cursor;
          const page = await douyinFollowPage(cursor);
          if (!alive()) return "stale";
          d.pages += 1;
          for (const item of page.items) {
            seen.add(item.uid);
            d.meta.set(item.uid, mergeDouyinFollow(d.meta.get(item.uid), item));
          }
          publishDouyin();
          setPageProgress({ done: d.pages, total: page.hasMore ? d.pages + 1 : d.pages });
          if (!page.hasMore || !page.nextCursor || page.nextCursor === cursor) {
            if (restart) {
              // 只移除本次重读未出现、且不是首屏有效在播的旧项。
              for (const [uid, item] of Array.from(d.meta.entries())) {
                if (!seen.has(uid) && !(item.isLive && item.webRid)) d.meta.delete(uid);
              }
              publishDouyin();
            }
            d.cursor = null;
            d.errorText = "";
            setPhase("ready");
            setFollowErrorMessage("");
            resumeRef.current = null;
            return "ok";
          }
          d.cursor = page.nextCursor;
          await wait(180);
        }
      } catch (err) {
        if (!alive()) return "stale";
        // 游标判定只看原始错误消息，不受面向用户的文案翻译影响。
        d.errorText =
          err instanceof Error
            ? err.message
            : err && typeof err === "object" && "message" in err
              ? String((err as { message?: unknown }).message ?? "")
              : String(err);
        setFollowErrorMessage(describeError(err));
        // 首屏已成功时保留已加载列表与勾选，可先导入在播项，稍后从失败游标续取。
        setPhase(d.firstDone ? "ready" : "followError");
        resumeRef.current = () => resumeDouyin();
        return "error";
      }
    }

    async function resumeDouyin(): Promise<void> {
      const d = douyinRef.current;
      if (!d.firstDone) {
        await startDouyin();
        return;
      }
      const hadCursor = d.cursor;
      const outcome = await loadDouyinPages(false);
      if (outcome !== "error" || !alive()) return;
      if (hadCursor !== null && isCursorRejected(d.errorText)) {
        await loadDouyinPages(true);
      }
    }

    async function startDouyin(): Promise<void> {
      const d = douyinRef.current;
      d.firstDone = false;
      d.cursor = null;
      d.pages = 0;
      d.errorText = "";
      setPhase("follows");
      try {
        // 首屏优先：在播流先到即可展示与勾选，后续离线关注在后台补齐。
        const live = await douyinLiveFollows();
        if (!alive()) return;
        for (const item of live) d.meta.set(item.uid, item);
        d.firstDone = true;
        publishDouyin();
        setPageProgress({ done: 0, total: 1 });
        setFollowErrorMessage("");
      } catch (err) {
        if (!alive()) return;
        setFollowErrorMessage(describeError(err));
        setPhase("followError");
        resumeRef.current = () => startDouyin();
        return;
      }
      await loadDouyinPages(false);
    }

    const publishFollowList = () => {
      const items = Array.from(followStatuses.current.values());
      const rowKey = (status: LiveStatus) =>
        source === "huya" ? (status.uid || status.roomId || "") : (status.roomId ?? status.uid);
      setUsers(items.map((status) => ({ uid: rowKey(status), uname: status.uname, avatarUrl: status.avatarUrl })));
      setStatuses(new Map(items.map((status) => [rowKey(status), status])));
      setTotal(items.length);
    };

    let soopRetryBatch: string | undefined;
    const startSoop = async () => {
      setNeedsLogin(false);
      setPhase("follows");
      try {
        const page = await soopFollowPage(soopRetryBatch);
        if (!alive()) return;
        followStatuses.current = new Map(page.items.map(row => [row.uid, row]));
        soopRetryBatch = page.resumable ? page.batch : undefined;
        setSoopPage(page);
        setGroup(current => !page.groupsKnown || (current.startsWith("+") && !page.groups[current.slice(1)]) ? "" : current);
        publishFollowList();
        setPageProgress({ done: page.items.length, total: page.total });
        setPhase(page.complete ? "ready" : "partial");
        setFollowErrorMessage(page.complete ? "" : t(page.resumable ? "soop.resumePage" : "soop.partial"));
        resumeRef.current = page.complete && page.groupsKnown ? null : startSoop;
      } catch (e) {
        if (!alive()) return;
        setFollowErrorMessage(describeError(e));
        setPhase("followError");
        setNeedsLogin((e as {code?: string})?.code === "soop_login");
        resumeRef.current = startSoop;
      }
    };

    const startFollowPages = async () => {
      const ref = pageRef.current;
      const rowKey = (status: LiveStatus) =>
        source === "huya" ? (status.uid || status.roomId || "") : (status.roomId ?? status.uid);
      try {
        for (;;) {
          if (!alive()) return;
          if (ref.pages > 0 && ref.nextPage > ref.pages) break;
          const page = ref.nextPage;
          setPhase("follows");
          const next = source === "huya" ? await huyaFollowPage(page) : await douyuFollowPage(page);
          if (!alive()) return;
          for (const status of next.items) {
            const key = rowKey(status);
            if (key) followStatuses.current.set(key, status);
          }
          const pages = Math.max(
            1,
            next.pageCount || Math.ceil(Math.max(next.total, next.items.length) / (next.pageSize || 120)),
          );
          ref.pages = pages;
          publishFollowList();
          setPageProgress({ done: page, total: pages });
          ref.nextPage = page + 1;
          if (page >= pages) break;
          await wait(180);
        }
        if (!alive()) return;
        setPhase("ready");
        setFollowErrorMessage("");
        resumeRef.current = null;
      } catch (err) {
        if (!alive()) return;
        // 失败页保留为 nextPage：已加载列表、勾选和选项保留，重试从该页续取。
        setFollowErrorMessage(describeError(err));
        setPhase("followError");
        resumeRef.current = () => startFollowPages();
      }
    };

    void (async () => {
      const key = await currentAccountKey(source);
      if (!alive()) return;
      op.accountKey = key;
      if (source === "bilibili") await startBili();
      else if (source === "douyin") await startDouyin();
      else if (source === "soop") {
        if (key === "soop:none" || key.endsWith(":expired")) {
          setNeedsLogin(true);
          setPhase("followError");
          return;
        }
        await startSoop();
      }
      else await startFollowPages();
    })();

    return () => {
      if (opRef.current === op) opRef.current = null;
      if (source === "soop") void soopCancelFollow().catch(() => {});
    };
  }, [open, source, sessionNonce]);

  // 切账号：立即废弃旧上下文（含勾选/结果/游标），按新账号重开本次弹窗读取。
  useEffect(() => {
    if (!open) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let revision = 0;
    void onAccountRefresh(async () => {
      const op = opRef.current;
      if (disposed || !op || !op.accountKey || showLogin) return;
      const current = ++revision;
      const key = await currentAccountKey(source);
      if (disposed || current !== revision || op !== opRef.current || op.accountKey === key) return;
      if (key === `${source}:unknown`) return;
      if (source !== "soop" && sameFollowIdentity(op.accountKey, key)) {
        const wasUnavailable = /:(expired|suspended)$/.test(op.accountKey);
        op.accountKey = key;
        // Keep earlier pages and selections, and only resume an interrupted read.
        if (wasUnavailable && key.endsWith(":ok") && cooldownRef.current <= Date.now()) {
          void runResume();
        }
        return;
      }
      setSessionNonce((value) => value + 1);
    })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [open, source, showLogin]);

  // 冷却倒计时只控制重试入口，不自动发请求，更不自动提交导入。
  useEffect(() => {
    if (cooldownUntil <= Date.now()) {
      setCooldownLeft(0);
      return;
    }
    const tick = () => setCooldownLeft(Math.max(0, Math.ceil((cooldownUntil - Date.now()) / 1000)));
    tick();
    const timer = window.setInterval(tick, 500);
    return () => window.clearInterval(timer);
  }, [cooldownUntil]);

  async function runResume() {
    if (resumingRef.current) return;
    const op = opRef.current;
    const fn = resumeRef.current;
    if (!op || !fn) return;
    resumingRef.current = true;
    setResuming(true);
    try {
      await fn();
    } finally {
      if (opRef.current === op) {
        resumingRef.current = false;
        setResuming(false);
      }
    }
  }

  const activeRooms = open ? rooms : null;
  const existing = useMemo(() => {
    const keys = new Set<string>();
    if (!activeRooms) return keys;
    for (const view of activeRooms) {
      if (view.room.platform !== source) continue;
      keys.add(view.room.roomKey);
      if (view.room.platformUid) keys.add(view.room.platformUid);
      if (source !== "soop" && view.room.internalRoomId) keys.add(view.room.internalRoomId);
    }
    // 关注池里的主播还没建房，但已经导入过，不能再重复添加。
    if (source === "douyin") {
      for (const item of douyinMeta.values()) {
        if (item.inPool || item.promotedRoomId) keys.add(item.uid);
      }
    }
    return keys;
  }, [activeRooms, source, douyinMeta]);

  // 先手动添加、后导入关注的抖音 / 虎牙 / 斗鱼房间：已经建房但 batch_follow 还是 0。
  // 允许再次勾选，导入时后端只补批量标记，不会重复建房。
  const batchUpgradableKeys = useMemo(() => {
    const keys = new Set<string>();
    if (!activeRooms) return keys;
    if (source !== "douyin" && source !== "huya" && source !== "douyu") return keys;
    for (const view of activeRooms) {
      if (view.room.platform !== source || view.room.batchFollow) continue;
      keys.add(view.room.roomKey);
      if (view.room.platformUid) keys.add(view.room.platformUid);
      if (view.room.internalRoomId) keys.add(view.room.internalRoomId);
    }
    return keys;
  }, [activeRooms, source]);

  const isExisting = (user: FollowingUser, status?: LiveStatus) =>
    existing.has(user.uid) ||
    (!!status?.roomId && existing.has(status.roomId)) ||
    (source !== "soop" && !!status?.shortId && existing.has(status.shortId));
  const isBatchUpgradable = (user: FollowingUser, status?: LiveStatus) =>
    (source === "douyin" || source === "huya" || source === "douyu") &&
    (batchUpgradableKeys.has(user.uid) ||
      (!!status?.roomId && batchUpgradableKeys.has(status.roomId)) ||
      (!!status?.shortId && batchUpgradableKeys.has(status.shortId)));
  const canImport = (user: FollowingUser, status?: LiveStatus) => {
    // 抖音允许把离线关注放进关注池；已有的手动房允许补成批量房。
    if (isBatchUpgradable(user, status)) return true;
    if (source === "douyin") {
      return !isExisting(user, status) && douyinMeta.has(user.uid);
    }
    if (isExisting(user, status)) return false;
    return !!status?.roomId;
  };

  // 列表合并、状态补查或游标重读后，只保留仍可导入的勾选；稳定身份未失效的选择不动。
  useEffect(() => {
    setSelected((current) => {
      if (current.size === 0) return current;
      const next = new Set<string>();
      for (const user of users) {
        if (current.has(user.uid) && canImport(user, statuses.get(user.uid))) next.add(user.uid);
      }
      return next.size === current.size ? current : next;
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [users, statuses, source, existing, batchUpgradableKeys, douyinMeta]);

  const filtered = useMemo(() => {
    if (!open) return [];
    const text = query.trim().toLowerCase();
    return users.filter((user) => {
      const status = statuses.get(user.uid);
      if (source === "soop" && group) {
        const tags = soopPage?.memberships[user.uid] ?? [];
        if (group === "-" ? tags.length > 0 : !tags.includes(group.slice(1))) return false;
      }
      if (text && !user.uid.toLowerCase().includes(text) && !user.uname.toLowerCase().includes(text) && !(status?.title ?? "").toLowerCase().includes(text)) {
        return false;
      }
      switch (filter) {
        case "live":
          return !!status?.isLive;
        case "room":
          return source === "soop" ? !status?.isLive && !soopUnknown.has(user.uid) : !!status?.roomId;
        case "new":
          return canImport(user, status);
        case "existing":
          return isExisting(user, status);
        default:
          return true;
      }
    });
  }, [open, users, statuses, query, filter, existing, batchUpgradableKeys, source, group, soopPage, soopUnknown, douyinMeta]);

  const counts = useMemo(() => {
    let live = 0;
    let room = 0;
    let added = 0;
    let fresh = 0;
    let pool = 0;
    if (!open) return { all: 0, live, room, existing: added, new: fresh, pool };
    for (const user of users) {
      const status = statuses.get(user.uid);
      if (status?.isLive) live += 1;
      if (source === "soop" ? !status?.isLive && !soopUnknown.has(user.uid) : status?.roomId) room += 1;
      if (isExisting(user, status)) added += 1;
      if (canImport(user, status)) fresh += 1;
      const meta = douyinMeta.get(user.uid);
      if (meta?.inPool && !meta.promotedRoomId) pool += 1;
    }
    return { all: users.length, live, room, existing: added, new: fresh, pool };
  }, [open, users, statuses, existing, douyinMeta, batchUpgradableKeys, source, soopUnknown]);

  // 全选检查全部筛选结果，与当前挂载的可见行分开。
  const visibleSelectable = useMemo(
    () => filtered.filter((user) => canImport(user, statuses.get(user.uid))),
    [filtered, statuses, source, existing, batchUpgradableKeys, douyinMeta],
  );
  const allVisibleSelected =
    visibleSelectable.length > 0 && visibleSelectable.every((user) => selected.has(user.uid));
  const someVisibleSelected = visibleSelectable.some((user) => selected.has(user.uid));

  function toggle(user: FollowingUser) {
    if (!canImport(user, statuses.get(user.uid))) return;
    setSelected((current) => {
      const next = new Set(current);
      if (next.has(user.uid)) next.delete(user.uid);
      else next.add(user.uid);
      return next;
    });
  }

  function toggleVisible() {
    setSelected((current) => {
      const next = new Set(current);
      if (allVisibleSelected) {
        for (const user of visibleSelectable) next.delete(user.uid);
      } else {
        for (const user of visibleSelectable) next.add(user.uid);
      }
      return next;
    });
  }

  async function submit() {
    const op = opRef.current;
    if (
      !op ||
      op.source !== source ||
      importing ||
      !canTriggerFollowImport({ phase, source, userCount: users.length, importing })
    ) {
      return;
    }
    const chosen = users
      .filter((user) => selected.has(user.uid))
      .map((user) => ({
        user,
        status: statuses.get(user.uid),
        meta: douyinMeta.get(user.uid),
      }))
      .filter((item) => canImport(item.user, item.status));
    if (chosen.length === 0) {
      notify.info(t("monitor.importFollow.nothingSelected"));
      return;
    }

    setImporting(true);
    setResult(null);
    setPoolResult(null);
    setPendingImport(new Set());
    try {
      let imported: RoomsImportResult | null = null;
      let pooled: DouyinPoolAddResult | null = null;
      const acceptImport = (value: RoomsImportResult) => {
        if (opRef.current !== op) return;
        setResult(value);
        setPendingImport(new Set(value.pending ?? []));
      };

      if (source === "douyin") {
        // 在播有 web_rid 的直接建房；已存在的手动房走 roomsImport 升级补批量标记；
        // 只有尚未建房且无直播间的关注才进关注池，绝不把已添加离线房重复入池。
        const plan = planDouyinImport(rooms.map((view) => view.room), chosen);
        if (plan.roomInputs.length > 0) {
          imported = await roomsImport(plan.roomInputs, monitor, autoRecord);
          acceptImport(imported);
        }

        if (plan.pending.length > 0) {
          // 建房与入池是两次 IPC。建房期间若已切号，保留完成的导入，停止追加旧账号的待首播项。
          const account = await currentAccountKey(source);
          if (opRef.current !== op || !sameFollowIdentity(op.accountKey, account)) {
            if (imported) await onImported?.();
            if (opRef.current === op) notify.warning(t("error.accountChanged"));
            return;
          }
          pooled = await douyinPoolAdd(plan.pending, monitor, autoRecord);
          if (opRef.current === op) {
            for (const item of plan.pending) pooledUids.current.add(item.uid);
            setPoolResult(pooled);
            setDouyinMeta((current) => {
              const next = new Map(current);
              for (const item of plan.pending) next.set(item.uid, { ...item, inPool: true });
              return next;
            });
          }
        }
      } else {
        const items: ImportRoomInput[] = chosen.map(({ user, status }) => ({
          platform: source,
          uid: user.uid,
          roomId: status?.roomId as string,
          shortId: status?.shortId ?? null,
          uname: status?.uname || user.uname,
          title: status?.title ?? "",
          avatarUrl: status?.avatarUrl ?? user.avatarUrl,
          coverUrl: status?.coverUrl ?? null,
          areaName: status?.areaName ?? null,
          isLive: status?.isLive ?? false,
          startedAt: status?.startedAt ?? null,
          startedAtSource: null,
          online: status?.online ?? null,
          videoLoop: status?.videoLoop ?? false,
          internalRoomId: null,
        }));
        imported = await roomsImport(items, monitor, autoRecord, source === "soop" ? soopPage?.batch : undefined);
        acceptImport(imported);
      }

      if (opRef.current === op) setSelected(new Set());
      await onImported?.();
      if (imported && imported.failed.length > 0) {
        notify.warning(
          t("monitor.importFollow.failedTitle"),
          describeError(imported.failed[0].message),
        );
      } else {
        const parts: string[] = [];
        if (imported) {
          parts.push(
            t("monitor.importFollow.doneBody", {
              added: imported.added,
              existing: imported.existing,
            }),
          );
          if ((imported.pending?.length ?? 0) > 0) {
            parts.push(t("monitor.importFollow.pendingDone", { n: imported.pending.length }));
          }
        }
        if (pooled) {
          parts.push(
            t("monitor.importFollow.poolDoneBody", {
              added: pooled.added,
              updated: pooled.updated,
            }),
          );
        }
        notify.success(t("monitor.importFollow.done"), parts.join(" · "));
      }
    } catch (err) {
      notify.error(err);
    } finally {
      if (opRef.current === op) setImporting(false);
    }
  }

  const filterLabel: Record<Filter, string> = {
    all: t("monitor.importFollow.filterAll"),
    live: t("monitor.importFollow.filterLive"),
    room: t(source === "soop" ? "monitor.importFollow.offline" : "monitor.importFollow.filterRoom"),
    new: t("monitor.importFollow.filterNew"),
    existing: t("monitor.importFollow.filterExisting"),
  };
  const safeFollowError = followErrorMessage.trim();
  const loadState = followLoadViewState({
    phase,
    source,
    userCount: users.length,
    pageDone: pageProgress.done,
    pageTotal: pageProgress.total,
    followErrorMessage: safeFollowError,
    pendingStatusCount: pendingUids.size,
  });
  const resumeButtonLabel =
    phase === "ready"
      ? t("monitor.importFollow.continueRead")
      : t("monitor.importFollow.retry");
  const followFailedFallback =
    source === "douyin"
      ? t("monitor.importFollow.followFailedDouyin")
      : source === "douyu"
        ? t("monitor.importFollow.followFailedDouyu")
        : source === "soop" ? t("soop.followFailed") : source === "huya" ? t("monitor.importFollow.followFailedHuya")
          : t("monitor.importFollow.followFailed");
  const statusHint =
    loadState.kind === "loading_follows"
      ? source === "douyin"
        ? t("monitor.importFollow.loadingDouyin", { done: pageProgress.done, n: users.length })
        : source === "douyu"
          ? t("monitor.importFollow.loadingDouyu", { done: pageProgress.done, total: pageProgress.total })
          : source === "soop" ? t("soop.loading") : source === "huya" ? t("monitor.importFollow.loadingHuya", { done: pageProgress.done, total: pageProgress.total })
            : t("monitor.importFollow.loading", { done: pageProgress.done, total: pageProgress.total })
      : loadState.kind === "loading_status"
        ? t("monitor.importFollow.statusLoading", { n: users.length })
        : loadState.kind === "follow_error_empty"
          ? t("monitor.importFollow.followFailedSummary")
          : loadState.kind === "follow_error_partial"
            ? t("monitor.importFollow.followPartialSummary", { n: users.length })
            : loadState.kind === "status_error"
              ? t("monitor.importFollow.statusFailedSummary", { n: users.length })
              : loadState.kind === "status_pending"
                ? t("monitor.importFollow.statusPendingSummary", {
                    total: users.length,
                    pending: pendingUids.size,
                  })
                : source === "douyin"
                  ? t("monitor.importFollow.summaryDouyin", {
                      total: users.length,
                      live: counts.live,
                      pool: counts.pool,
                    })
                  : source === "douyu"
                    ? t("monitor.importFollow.summaryDouyu", { total: users.length, live: counts.live })
                    : source === "soop" ? t("soop.summary", { total: users.length, live: counts.live }) : source === "huya" ? t("monitor.importFollow.summaryHuya", { total: users.length, live: counts.live })
                      : t("monitor.importFollow.summary", { total, room: counts.room, live: counts.live });
  const sourceLabel = {
    bilibili: t("monitor.importFollow.platformBilibili"),
    douyu: t("monitor.importFollow.platformDouyu"),
    douyin: t("monitor.importFollow.platformDouyin"),
    huya: t("monitor.importFollow.platformHuya"),
    soop: t("platformName.soop"),
  };

  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        if (!next && importing) return;
        onOpenChange(next);
      }}
    >
      <DialogContent
        title={
          source === "douyin"
            ? t("monitor.importFollow.titleDouyin")
            : source === "douyu"
              ? t("monitor.importFollow.titleDouyu")
              : source === "soop" ? t("soop.title") : source === "huya" ? t("monitor.importFollow.titleHuya")
                : t("monitor.importFollow.title")
        }
        description={
          source === "douyin"
            ? t("monitor.importFollow.descriptionDouyin")
            : source === "douyu"
              ? t("monitor.importFollow.descriptionDouyu")
              : source === "soop" ? t("soop.description") : source === "huya" ? t("monitor.importFollow.descriptionHuya")
                : t("monitor.importFollow.description")
        }
        size="lg"
      >
        <div className="flex h-[min(560px,calc(100dvh-200px))] min-h-[360px] flex-col">
          <div className="mb-3 flex items-center justify-between gap-3">
            <Segmented
              items={SOURCES.map((key) => ({ key, label: sourceLabel[key], disabled: importing }))}
              value={source}
              onChange={(next) => {
                if (importing) return;
                setSource(next);
              }}
            />
            <span className="min-w-0 truncate text-caption text-faint">
              {source === "douyin"
                ? t("monitor.importFollow.platformHintDouyin")
                : source === "douyu"
                  ? t("monitor.importFollow.platformHintDouyu")
                  : source === "soop" ? t("soop.platformHint") : source === "huya" ? t("monitor.importFollow.platformHintHuya")
                    : t("monitor.importFollow.platformHintBilibili")}
            </span>
          </div>

          {source === "soop" && needsLogin ? (
            <div className="flex items-center justify-between gap-3 rounded-card border border-line bg-raised/40 px-3 py-2.5">
              <span className="text-body text-ink">{t("soop.hint")}</span>
              <Button size="sm" variant="primary" onClick={() => setShowLogin(true)}>{t("soop.submit")}</Button>
              {showLogin && <SoopSignInDialog close={() => setShowLogin(false)}
                onSuccess={() => setSessionNonce(n => n + 1)}/>}
            </div>
          ) : <div className="flex items-start gap-3 rounded-card border border-line bg-raised/40 px-3 py-2.5">
            <div className="min-w-0 flex-1">
              <div className="text-body text-ink">{statusHint}</div>
              <div className="mt-1.5 h-1 overflow-hidden rounded-full bg-line">
                <div
                  className={cx(
                    "h-full rounded-full transition-[width] duration-300",
                    loadState.progressTone === "warn" ? "bg-warn" : "bg-accent",
                  )}
                  style={{ width: `${loadState.progressPercent}%` }}
                />
              </div>
            </div>
          {phase === "partial" ||
            phase === "followError" ||
            phase === "statusError" ||
            (phase === "ready" &&
              ((source === "soop" && !soopPage?.groupsKnown) || (source === "bilibili" && pendingUids.size > 0) ||
                (source === "douyin" && safeFollowError !== ""))) ? (
              <Button
                size="sm"
                variant="secondary"
                disabled={
                  resuming || importing ||
                  (phase === "ready" && source === "bilibili" && cooldownLeft > 0)
                }
                onClick={() => void runResume()}
              >
                {resumeButtonLabel}
              </Button>
            ) : null}
          </div>}

          {!needsLogin && loadState.kind === "follow_error_empty" ? (
            <InlineAlert tone="warning" className="mt-3">
              {safeFollowError || followFailedFallback}
            </InlineAlert>
          ) : null}
          {source === "soop" && !!soopPage?.invalidIdentities && (
            <InlineAlert tone="warning" className="mt-3">
              {t("soop.invalidIdentities", { n: soopPage.invalidIdentities })}
            </InlineAlert>
          )}
          {loadState.kind === "follow_error_partial" ? (
            <InlineAlert tone="warning" className="mt-3">
              {safeFollowError
                ? t("monitor.importFollow.pagePartial", { message: safeFollowError })
                : followFailedFallback}
            </InlineAlert>
          ) : null}
          {loadState.kind === "status_error" ? (
            <InlineAlert tone="warning" className="mt-3">
              {safeFollowError || t("monitor.importFollow.statusFailed")}
            </InlineAlert>
          ) : null}
          {source === "bilibili" && phase === "ready" && safeFollowError ? (
            <InlineAlert tone="warning" className="mt-3">
              {t("monitor.importFollow.statusPartial", { message: safeFollowError })}
            </InlineAlert>
          ) : null}
          {source === "bilibili" && phase === "ready" && pendingUids.size > 0 ? (
            <InlineAlert tone="warning" className="mt-3">
              {cooldownLeft > 0
                ? t("monitor.importFollow.statusPendingCooldown", { n: pendingUids.size, s: cooldownLeft })
                : t("monitor.importFollow.statusPending", { n: pendingUids.size })}
            </InlineAlert>
          ) : null}
          {result || poolResult ? (
            <InlineAlert
              tone={
                result && (result.failed.length > 0 || (result.pending?.length ?? 0) > 0)
                  ? "warning"
                  : "success"
              }
              className="mt-3"
            >
              {result
                ? t("monitor.importFollow.doneBody", {
                    added: result.added,
                    existing: result.existing,
                  })
                : null}
              {result && poolResult ? " · " : null}
              {poolResult
                ? t("monitor.importFollow.poolDoneBody", {
                    added: poolResult.added,
                    updated: poolResult.updated,
                  })
                : null}
              {result && (result.pending?.length ?? 0) > 0
                ? " · " + t("monitor.importFollow.pendingDone", { n: result.pending.length })
                : ""}
              {result && result.failed.length > 0
                ? " · " + t("monitor.importFollow.failedCount", { n: result.failed.length })
                : ""}
            </InlineAlert>
          ) : null}

          <div className="mt-3 flex flex-wrap items-center gap-1.5">
            {source === "soop" && soopPage && (soopPage.groupsKnown ? (
              <select aria-label={t("soop.allGroups")} className="max-w-36 rounded-card border border-line bg-canvas p-1 text-caption text-ink"
                value={group} onChange={event => setGroup(event.target.value)}>
                <option value="">{t("soop.allGroups")}</option>
                {groups.map(({ id, label }) => <option key={id} value={"+" + id}>{label}</option>)}
                <option value="-">{t("soop.ungrouped")}</option>
              </select>
            ) : <span className="text-caption text-warn">{t("soop.groupsError")}</span>)}
            {FILTERS.map((key) => (
              <PageChip key={key} active={filter === key} onClick={() => setFilter(key)}>
                {filterLabel[key]}
                <span className="tnum ml-1.5 text-caption opacity-60">
                  {followFilterCountText(key, counts[key], loadState)}
                </span>
              </PageChip>
            ))}
            <input
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              placeholder={t("monitor.importFollow.search")}
              spellCheck={false}
              className={cx(fieldClass("md"), "ml-auto w-[170px]")}
            />
          </div>

          <div className="mt-2 flex items-center gap-2 border-y border-line py-2">
            <Checkbox
              checked={allVisibleSelected ? true : someVisibleSelected ? "indeterminate" : false}
              disabled={visibleSelectable.length === 0}
              onCheckedChange={toggleVisible}
              aria-label={t("monitor.importFollow.selectAll")}
            />
            <button
              type="button"
              onClick={toggleVisible}
              disabled={visibleSelectable.length === 0}
              className="focus-ring rounded-ctl px-1 text-body text-muted hover:text-ink disabled:opacity-50"
            >
              {t("monitor.importFollow.selectAll")}
            </button>
            <span className="tnum text-caption text-faint">
              {t("monitor.importFollow.selected", { n: selected.size })}
            </span>
            {selected.size > 0 ? (
              <button
                type="button"
                onClick={() => setSelected(new Set())}
                className="focus-ring rounded-ctl px-1 text-caption text-faint hover:text-ink"
              >
                {t("monitor.importFollow.clear")}
              </button>
            ) : null}
          </div>

          <div className="min-h-0 flex-1 overflow-auto py-1">
            {(phase === "follows" || phase === "status") &&
            !(source === "douyin" && phase === "follows" && users.length > 0) ? (
              <div className="grid h-[190px] place-items-center text-body text-faint">
                <span className="flex items-center gap-2">
                  <span className="h-3.5 w-3.5 animate-spin rounded-full border-[1.5px] border-line-strong border-t-accent" />
                  {statusHint}
                </span>
              </div>
            ) : filtered.length === 0 ? (
              <div className="grid h-[190px] place-items-center text-body text-faint">
                {needsLogin ? t("soop.signInToLoad") : loadState.isEmptyFailure
                  ? t("monitor.importFollow.emptyFollowFailed", { action: resumeButtonLabel })
                  : users.length === 0
                    ? t("monitor.importFollow.emptyFollows")
                    : t("monitor.importFollow.emptyFilter")}
              </div>
            ) : (
              <VirtualRows
                items={filtered}
                getKey={byUid}
                estimate={54}
                filterKey={JSON.stringify([source, group, filter, query])}
                renderRow={user => {
                  const status = statuses.get(user.uid);
                  const meta = douyinMeta.get(user.uid);
                  const pooled = !!meta?.inPool && !meta.promotedRoomId;
                  const added = isExisting(user, status);
                  const batchJoin = isBatchUpgradable(user, status);
                  const selectable = canImport(user, status);
                  const checked = selected.has(user.uid);
                  const statusPending = source === "soop" ? soopUnknown.has(user.uid) : source === "bilibili" && pendingUids.has(user.uid);
                  const pendingConfirm = !!status?.roomId && pendingImport.has(status.roomId);
                  return (
                    <div
                      key={user.uid}
                      className={cx(
                        "flex min-w-0 items-center gap-3 rounded-card px-2 py-2 transition-colors",
                        selectable ? "hover:bg-raised/60" : "opacity-60",
                      )}
                    >
                      <Checkbox
                        checked={checked}
                        disabled={!selectable || importing}
                        onCheckedChange={() => toggle(user)}
                        aria-label={user.uname}
                      />
                      <FollowAvatar platform={source} user={user} />
                      <div className="min-w-0 flex-1 overflow-hidden">
                        <div className="flex min-w-0 items-center gap-2">
                          <span className="min-w-0 truncate text-body font-medium text-ink" title={user.uname}>
                            {user.uname}
                          </span>
                          {source === "soop" && <span className="truncate text-caption text-faint">{user.uid}</span>}
                          {status?.isLive && !pendingConfirm ? (
                            <Chip tone="live">
                              {t("monitor.importFollow.live")}
                            </Chip>
                          ) : null}
                          {statusPending ? (
                            <Chip tone="warn">{t("monitor.importFollow.statusPendingChip")}</Chip>
                          ) : null}
                          {pendingConfirm ? (
                            <Chip tone="warn">{t("monitor.importFollow.pendingConfirmChip")}</Chip>
                          ) : null}
                          {pooled ? (
                            <Chip tone="accent">{t("monitor.importFollow.poolChip")}</Chip>
                          ) : added ? (
                            <Chip tone="accent">{t("monitor.importFollow.existing")}</Chip>
                          ) : null}
                          {batchJoin ? (
                            <Chip tone="accent">{t("monitor.importFollow.batchJoinChip")}</Chip>
                          ) : null}
                        </div>
                        <div className="mt-0.5 truncate text-caption text-faint" title={status?.title}>
                          {statusPending
                            ? t(source === "soop" ? "soop.statusPendingHint" : "monitor.importFollow.statusPendingHint")
                            : pooled
                              ? t("monitor.importFollow.poolHint")
                              : status?.roomId
                                ? status.title || t("monitor.importFollow.unnamed")
                                : t("monitor.importFollow.noRoom")}
                        </div>
                      </div>
                      <div className="flex shrink-0 items-center gap-2 whitespace-nowrap">
                        {status?.areaName ? (
                          <span className="hidden max-w-[84px] truncate text-caption text-faint sm:block">
                            {status.areaName}
                          </span>
                        ) : null}
                        <span className="tnum min-w-[52px] whitespace-nowrap text-right text-caption text-faint">
                          {statusPending
                            ? "—"
                            : pooled
                              ? t("monitor.importFollow.offline")
                              : status?.isLive && (status.online ?? 0) > 0
                                ? t("monitor.importFollow.online", { n: status.online })
                                : status?.isLive ? "—" : status?.roomId
                                  ? t("monitor.importFollow.offline")
                                  : "—"}
                        </span>
                      </div>
                    </div>
                  );
                }}
              />
            )}
          </div>

          <div className="mt-1 grid grid-cols-2 gap-2 border-t border-line pt-3">
            <div className="flex items-center gap-2 rounded-card border border-line px-2.5 py-2">
              <div className="min-w-0 flex-1">
                <div className="text-body text-ink">{t("monitor.importFollow.monitor")}</div>
                <div className="mt-0.5 text-meta text-faint">{t("monitor.importFollow.monitorHint")}</div>
              </div>
              <Switch
                checked={monitor}
                onChange={(next) => {
                  setMonitor(next);
                  if (!next) setAutoRecord(false);
                }}
                label={t("monitor.importFollow.monitor")}
              />
            </div>
            <div className="flex items-center gap-2 rounded-card border border-line px-2.5 py-2">
              <div className="min-w-0 flex-1">
                <div className="text-body text-ink">{t("monitor.importFollow.autoRecord")}</div>
                <div className="mt-0.5 text-meta text-faint">
                  {monitor
                    ? t("monitor.importFollow.autoRecordHint")
                    : t("monitor.importFollow.autoRecordDisabled")}
                </div>
              </div>
              <Switch
                checked={autoRecord}
                disabled={!monitor}
                onChange={setAutoRecord}
                label={t("monitor.importFollow.autoRecord")}
              />
            </div>
          </div>

          <div className="mt-3 flex items-center justify-end gap-2">
            <Button size="lg" variant="ghost" onClick={() => onOpenChange(false)} disabled={importing}>
              {t("monitor.cancel")}
            </Button>
            <Button
              size="lg"
              variant="primary"
              loading={importing}
              loadingLabel={t("monitor.importFollow.importing")}
              onClick={() => void submit()}
              disabled={
                importing ||
                selected.size === 0 ||
                !canTriggerFollowImport({ phase, source, userCount: users.length, importing })
              }
            >
              {t("monitor.importFollow.action", { n: selected.size })}
            </Button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  );
}
