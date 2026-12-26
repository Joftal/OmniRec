import { useCallback, useEffect, useMemo, useRef, useState, type ClipboardEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { CircleCheck, CircleX } from "lucide-react";
import { Button, StatusBadge, Switch, cx, fieldClass } from "../../components/ui/Controls";
import InfoTip from "../../components/ui/InfoTip";
import InlineAlert from "../../components/ui/InlineAlert";
import { Checkbox } from "../../components/arc/checkbox/checkbox";
import { PlatformBadge } from "../../components/ui/PlatformBadge";
import { useNotify } from "../../lib/notify";
import {
  describeError,
  proxyTest,
  type ProxyEntry,
  type ProxyRuntime,
  type ProxyTestResult,
} from "../../lib/ipc";
import {
  PROXY_PLATFORMS,
  checkProxyUrl,
  formatClockTime,
  formatTargetHostPort,
  groupProxyEntries,
  isCredentialProxyPaste,
  knownProxyPlatforms,
  normalizeProxyPlatforms,
  proxyRecheck,
  refreshProxyRuntime,
  remainingSeconds,
  toggleProxyPlatform,
  type ProxyUrlIssue,
} from "../../lib/proxy";
import { invalidateRequestSeq, isLatestRequestSeq, nextRequestSeq } from "../../lib/requestSequence";

export type ProxyDraftValue = {
  enabled: boolean;
  url: string;
  platforms: string[];
};

export type ProxyDraftPatch = {
  proxyEnabled?: boolean;
  proxyUrl?: string;
  proxyPlatforms?: string[];
};

type Props = {
  draft: ProxyDraftValue;
  dirty: boolean;
  runtime: ProxyRuntime | null;
  conflict: boolean;
  focusId: string | null;
  /** 并发冲突后重新读取最新已保存配置，只替换基线，保留当前草稿。 */
  onReloadSaved: () => Promise<void>;
  onChange: (patch: ProxyDraftPatch) => void;
};

type BadgeTone = "neutral" | "accent" | "ok" | "warn" | "rec";

const PLATFORM_HINT_KEYS: Record<string, string> = {
  bilibili: "proxy.platforms.platformHints.bilibili",
  douyu: "proxy.platforms.platformHints.douyu",
  huya: "proxy.platforms.platformHints.huya",
  douyin: "proxy.platforms.platformHints.douyin",
};

const STATE_TONE: Record<string, BadgeTone> = {
  direct: "neutral",
  unknown: "neutral",
  proxy: "ok",
  trying_direct: "accent",
  temporary_direct: "warn",
  unavailable: "rec",
  config_error: "rec",
  restricted: "warn",
};

const STATE_HINT_KEYS: Record<string, string> = {
  direct: "proxy.entries.hintDirect",
  unknown: "proxy.entries.hintUnknown",
  proxy: "proxy.entries.hintProxy",
  trying_direct: "proxy.entries.hintTrying",
  temporary_direct: "proxy.entries.hintTemporary",
  unavailable: "proxy.entries.hintUnavailable",
  config_error: "proxy.entries.hintConfig",
  restricted: "proxy.entries.hintRestricted",
};

const ACTIONABLE_HINT_STATES = new Set([
  "trying_direct",
  "temporary_direct",
  "unavailable",
  "config_error",
  "restricted",
]);

type TestOutcome = { key: string; results: ProxyTestResult[]; at: number };

type RuntimeDisplayEntry = {
  key: string;
  platform: string;
  purposes: string[];
  state: string;
  code: string | null;
  targetId: string | null;
  host: string | null;
  port: number | null;
  nextCheckMs: number | null;
  checkedAtMs: number | null;
  activeProxy: number;
  activeDirect: number;
  activeOld: number;
};

/**
 * 合并同一平台内展示信息相同的运行项：端点级配置错误会按 7 个用途各上报一条，
 * 合并后保留用途列表，并把代理/直连/旧线路连接数逐项累加（最近检测取较晚、下次复核取较早）。
 */
function mergeRuntimeEntries(platform: string, entries: ProxyEntry[]): RuntimeDisplayEntry[] {
  const merged = new Map<string, RuntimeDisplayEntry>();
  for (let index = 0; index < entries.length; index += 1) {
    const entry = entries[index];
    // purpose=probe 是手动重检结果，始终独立成行（不与其他用途合并，也不互相合并）。
    const signature =
      entry.purpose === "probe"
        ? ["probe", index, entry.state, entry.code ?? "", entry.targetId ?? ""].join("\u0000")
        : entry.state === "config_error"
          ? [entry.state, entry.code ?? ""].join("\u0000")
          : [
              entry.state,
              entry.code ?? "",
              entry.targetId ?? "",
              entry.host ?? "",
              entry.port ?? "",
              entry.checkedAtMs ?? "",
              entry.nextCheckMs ?? "",
            ].join("\u0000");
    const existing = merged.get(signature);
    if (existing) {
      if (!existing.purposes.includes(entry.purpose)) existing.purposes.push(entry.purpose);
      existing.activeProxy += entry.activeProxy || 0;
      existing.activeDirect += entry.activeDirect || 0;
      existing.activeOld += entry.activeOld || 0;
      if (
        entry.checkedAtMs != null &&
        (existing.checkedAtMs == null || entry.checkedAtMs > existing.checkedAtMs)
      ) {
        existing.checkedAtMs = entry.checkedAtMs;
      }
      if (
        entry.nextCheckMs != null &&
        (existing.nextCheckMs == null || entry.nextCheckMs < existing.nextCheckMs)
      ) {
        existing.nextCheckMs = entry.nextCheckMs;
      }
      continue;
    }
    merged.set(signature, {
      key: signature,
      platform,
      purposes: [entry.purpose],
      state: entry.state,
      code: entry.code,
      targetId: entry.targetId,
      host: entry.host,
      port: entry.port,
      nextCheckMs: entry.nextCheckMs,
      checkedAtMs: entry.checkedAtMs,
      activeProxy: entry.activeProxy || 0,
      activeDirect: entry.activeDirect || 0,
      activeOld: entry.activeOld || 0,
    });
  }
  return [...merged.values()];
}

/** 地址旁的最新测试结果摘要：直接显示通过/失败数量与失败阶段，并可跳到完整结果。 */
function TestOutcomeSummary({
  testBusy,
  testError,
  activeTest,
  staleTest,
  platformCount,
  onShowDetails,
}: {
  testBusy: boolean;
  testError: string | null;
  activeTest: TestOutcome | null;
  staleTest: boolean;
  platformCount: number;
  onShowDetails: () => void;
}) {
  const { t } = useTranslation();
  const labelPlatform = (platform: string) =>
    platform === ""
      ? t("proxy.test.addressOnlyRow")
      : t(`platformName.${platform}`, { defaultValue: platform });
  const labelStage = (stage: string) =>
    stage ? t(`proxy.stages.${stage}`, { defaultValue: stage }) : null;
  const labelCode = (code: string | null) =>
    code ? t(`proxy.codes.${code}`, { defaultValue: code }) : null;
  if (testBusy) {
    return (
      <div className="bg-canvas/70 px-5 py-3" role="status" aria-live="polite">
        <p className="text-caption leading-[17px] text-muted">{t("proxy.test.inProgress")}</p>
      </div>
    );
  }
  if (testError) {
    return (
      <div className="px-5 py-3">
        <InlineAlert tone="error">
          <p className="font-medium">{t("proxy.test.failedTitle")}</p>
          <p className="mt-0.5 break-words wrap-anywhere text-caption leading-[17px]">{testError}</p>
        </InlineAlert>
      </div>
    );
  }
  if (!activeTest) {
    if (!staleTest) return null;
    return (
      <div
        className="flex flex-wrap items-center justify-between gap-2 bg-canvas/70 px-5 py-2.5"
        role="status"
        aria-live="polite"
      >
        <p className="text-caption leading-[17px] text-warn">{t("proxy.test.stale")}</p>
        <Button size="sm" variant="ghost" onClick={onShowDetails}>
          {t("proxy.test.showDetails")}
        </Button>
      </div>
    );
  }

  const results = activeTest.results;
  const total = results.length;
  const failedResults = results.filter((result) => !result.ok);
  const failed = failedResults.length;
  const passed = total - failed;
  const addressOnly = platformCount === 0;
  const allPass = total > 0 && failed === 0;
  const tone: "success" | "warning" | "error" = total === 0 ? "warning" : allPass ? "success" : "error";
  let title: string;
  if (total === 0) {
    title = t("proxy.test.noResults");
  } else if (addressOnly) {
    title = failed === 0 ? t("proxy.test.summaryAddressPass") : t("proxy.test.summaryAddressFail");
  } else if (allPass) {
    title = t("proxy.test.summaryAllPass", { total, passed });
  } else if (passed === 0) {
    title = t("proxy.test.summaryAllFail", { total, failed });
  } else {
    title = t("proxy.test.summaryPartial", { total, passed, failed });
  }
  const single = addressOnly && total === 1 ? results[0] : null;

  return (
    <div className="px-5 py-3">
      <InlineAlert tone={tone} role={failed > 0 ? "alert" : "status"}>
        <div className="flex flex-wrap items-start justify-between gap-2">
          <div className="min-w-0 flex-1">
            <p className="font-medium">{title}</p>
            <p className="mt-0.5 text-caption leading-[17px]">
              {t("proxy.test.testedAt", { time: formatClockTime(activeTest.at) })}
              {single ? ` · ${t("proxy.test.elapsed", { ms: single.elapsedMs })}` : ""}
            </p>
            {failedResults.length > 0 ? (
              <ul className="mt-1.5 space-y-1 text-caption leading-[17px]">
                {failedResults.map((result, index) => {
                  const stageText = labelStage(result.stage);
                  const codeText = labelCode(result.code);
                  return (
                    <li
                      key={`${result.platform}:${index}`}
                      className="flex flex-wrap items-center gap-x-1.5 gap-y-0.5"
                    >
                      <span className="font-medium">{labelPlatform(result.platform)}</span>
                      {stageText ? <span>· {stageText}</span> : null}
                      {codeText ? <span>· {codeText}</span> : null}
                      {result.status != null ? (
                        <span>· {t("proxy.test.status", { status: result.status })}</span>
                      ) : null}
                    </li>
                  );
                })}
              </ul>
            ) : null}
          </div>
          <Button size="sm" variant="ghost" onClick={onShowDetails}>
            {t("proxy.test.showDetails")}
          </Button>
        </div>
      </InlineAlert>
    </div>
  );
}

function ProxyPanel({
  id,
  title,
  tip,
  badge,
  focus,
  children,
}: {
  id?: string;
  title: string;
  tip?: ReactNode;
  badge?: ReactNode;
  focus?: boolean;
  children: ReactNode;
}) {
  return (
    <section id={id} className={cx("space-y-2.5 rounded-panel", focus && "ring-2 ring-accent")}>
      <div className="flex items-center justify-between gap-2 px-0.5">
        <div className="flex items-center gap-1.5">
          <h3 className="text-body font-semibold tracking-[-0.005em] text-ink">{title}</h3>
          {tip ? <InfoTip content={tip} field={title} /> : null}
        </div>
        {badge ? <div className="flex items-center gap-2">{badge}</div> : null}
      </div>
      <div className="overflow-hidden rounded-panel border border-line bg-surface shadow-[var(--shadow-panel-soft)]">
        <div className="divide-y divide-line">{children}</div>
      </div>
    </section>
  );
}

function TestResultRow({ result }: { result: ProxyTestResult }) {
  const { t } = useTranslation();
  const addressOnly = result.platform === "";
  // 成功时后端固定返回 stage=done、code=ok：不展示无意义的「阶段：完成」，只保留源站状态码与耗时。
  const stageText =
    !result.ok && result.stage ? t(`proxy.stages.${result.stage}`, { defaultValue: result.stage }) : null;
  const codeText =
    !result.ok && result.code ? t(`proxy.codes.${result.code}`, { defaultValue: result.code }) : null;
  return (
    <div className="flex flex-wrap items-start justify-between gap-2 px-5 py-3">
      <div className="min-w-0">
        <div className="flex flex-wrap items-center gap-2">
          {result.ok ? (
            <CircleCheck className="h-4 w-4 shrink-0 text-ok" strokeWidth={1.8} aria-hidden="true" />
          ) : (
            <CircleX className="h-4 w-4 shrink-0 text-rec" strokeWidth={1.8} aria-hidden="true" />
          )}
          <span className="text-body font-medium text-ink">
            {addressOnly
              ? t("proxy.test.addressOnlyRow")
              : t(`platformName.${result.platform}`, { defaultValue: result.platform })}
          </span>
          <StatusBadge tone={result.ok ? "ok" : "rec"} size="sm" dot>
            {result.ok ? t("proxy.test.pass") : t("proxy.test.fail")}
          </StatusBadge>
        </div>
        {stageText || codeText || result.status != null ? (
          <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 pl-6 text-meta text-muted">
            {stageText ? <span>{t("proxy.test.stage", { stage: stageText })}</span> : null}
            {codeText ? <span>{t("proxy.test.code", { code: codeText })}</span> : null}
            {result.status != null ? <span>{t("proxy.test.status", { status: result.status })}</span> : null}
          </div>
        ) : null}
      </div>
      <span className="shrink-0 font-mono text-meta tabular-nums text-faint">
        {t("proxy.test.elapsed", { ms: result.elapsedMs })}
      </span>
    </div>
  );
}

function EntryRow({
  entry,
  nowMs,
  recheckBusy,
  recheckAllowed,
  onRecheck,
}: {
  entry: RuntimeDisplayEntry;
  nowMs: number;
  recheckBusy: string | null;
  recheckAllowed: boolean;
  onRecheck: (platform: string, targetId: string, rowKey: string) => void;
}) {
  const { t } = useTranslation();
  const isProbe = entry.purposes.length === 1 && entry.purposes[0] === "probe";
  // 后端 unknown+code=ok 表示复核通过但尚无业务成功记录；unknown+proxy_unknown 表示复核未通过。
  // 这两种情况不显示泛化的「未检测」或「原因：可用」，避免与真实业务状态混淆。
  const recheckPassed = entry.state === "unknown" && entry.code === "ok";
  const recheckFailed = entry.state === "unknown" && entry.code === "proxy_unknown";
  const probePassed = isProbe && entry.state === "proxy";
  let tone: BadgeTone = STATE_TONE[entry.state] ?? "neutral";
  let stateText = t(`proxy.states.${entry.state}`, {
    defaultValue: entry.state || t("proxy.states.unknown"),
  });
  let hintKey = STATE_HINT_KEYS[entry.state];
  let showHint = ACTIONABLE_HINT_STATES.has(entry.state);
  if (recheckPassed) {
    stateText = t("proxy.states.recheckPassed");
    tone = "accent";
    hintKey = "proxy.entries.hintRecheckPassed";
    showHint = true;
  } else if (recheckFailed) {
    stateText = t("proxy.states.recheckFailed");
    tone = "warn";
    hintKey = "proxy.entries.hintRecheckFailed";
    showHint = true;
  } else if (probePassed) {
    // 手动公开目标检测通过只说明代理能到达公开目标，不能表述成所有业务可用。
    stateText = t("proxy.states.probePassed");
    tone = "ok";
    hintKey = "proxy.entries.hintProbePassed";
    showHint = true;
  }
  const firstPurpose = entry.purposes[0] ?? "";
  const purposeText =
    entry.purposes.length > 1
      ? t("proxy.entries.multiPurposes", { n: entry.purposes.length })
      : t(`proxy.purposes.${firstPurpose}`, {
          defaultValue: firstPurpose || t("proxy.entry.unknownPurpose"),
        });
  const purposeNames = entry.purposes
    .map((purpose) =>
      t(`proxy.purposes.${purpose}`, {
        defaultValue: purpose || t("proxy.entry.unknownPurpose"),
      }),
    )
    .join(t("proxy.runtime.platformSeparator"));
  const target = entry.host ? formatTargetHostPort(entry.host, entry.port) : null;
  // 复核通过/未通过已由状态徽标与说明完整表达，不再拼出「未检测 · 原因：可用」这类矛盾组合。
  const codeText =
    !recheckPassed && !recheckFailed && !(probePassed && entry.code === "ok") && entry.code
      ? t(`proxy.codes.${entry.code}`, { defaultValue: entry.code })
      : null;
  const seconds = remainingSeconds(entry.nextCheckMs, nowMs);
  const targetId = entry.targetId;
  const canRecheckTarget =
    Boolean(targetId) && (entry.state === "restricted" || entry.state === "unavailable");
  const recheckKey = `target:${entry.platform}:${entry.key}`;
  const counts: string[] = [];
  if (entry.activeProxy > 0) counts.push(t("proxy.connections.proxy", { n: entry.activeProxy }));
  if (entry.activeDirect > 0) counts.push(t("proxy.connections.direct", { n: entry.activeDirect }));
  if (entry.activeOld > 0) counts.push(t("proxy.connections.old", { n: entry.activeOld }));
  const hasMeta =
    entry.purposes.length > 1 ||
    Boolean(codeText) ||
    entry.checkedAtMs != null ||
    seconds != null ||
    counts.length > 0;
  return (
    <div className="rounded-card border border-line/70 bg-canvas/50 px-3 py-2.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1">
          <span className="text-caption font-medium text-ink">{purposeText}</span>
          <StatusBadge tone={tone} dot size="sm">
            {stateText}
          </StatusBadge>
          {target ? <span className="font-mono text-meta text-muted">{t("proxy.target", { target })}</span> : null}
        </div>
        {canRecheckTarget && targetId ? (
          <Button
            size="sm"
            variant="ghost"
            loading={recheckBusy === recheckKey}
            loadingLabel={t("proxy.runtime.rechecking")}
            disabled={recheckBusy !== null || !recheckAllowed}
            onClick={() => onRecheck(entry.platform, targetId, `${entry.platform}:${entry.key}`)}
          >
            {t("proxy.runtime.recheckTarget")}
          </Button>
        ) : null}
      </div>
      {showHint && hintKey ? (
        <p className="mt-1.5 text-caption leading-[17px] text-muted">{t(hintKey)}</p>
      ) : null}
      {hasMeta ? (
        <div className="mt-1.5 flex flex-wrap items-center gap-x-3 gap-y-1 text-meta text-faint">
          {codeText ? (
            <span className="text-muted">{t("proxy.entry.reason", { reason: codeText })}</span>
          ) : null}
          {entry.checkedAtMs != null ? (
            <span>{t("proxy.runtime.checkedAt", { time: formatClockTime(entry.checkedAtMs) })}</span>
          ) : null}
          {seconds != null ? (
            <span className={seconds === 0 ? "font-medium text-accent-text" : undefined}>
              {seconds === 0
                ? t("proxy.runtime.nextCheckDue")
                : t("proxy.runtime.nextCheck", { seconds })}
            </span>
          ) : null}
          {counts.length > 0 ? <span>{counts.join(" · ")}</span> : null}
          {entry.purposes.length > 1 ? (
            <span>{t("proxy.entries.purposesList", { purposes: purposeNames })}</span>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

function RuntimeGroup({
  platform,
  entries,
  selected,
  nowMs,
  recheckBusy,
  recheckAllowed,
  onRecheck,
}: {
  platform: string;
  entries: ProxyEntry[];
  selected: boolean;
  nowMs: number;
  recheckBusy: string | null;
  recheckAllowed: boolean;
  onRecheck: (platform: string, targetId: string, rowKey: string) => void;
}) {
  const { t } = useTranslation();
  const displayEntries = useMemo(() => mergeRuntimeEntries(platform, entries), [platform, entries]);
  return (
    <div className="px-5 py-3.5">
      <div className="flex items-center gap-2">
        <PlatformBadge platform={platform} size="sm" />
        <span className="text-body font-medium text-ink">
          {t(`platformName.${platform}`, { defaultValue: platform })}
        </span>
        {selected ? (
          <StatusBadge tone="accent" size="sm">
            {t("proxy.platforms.selected")}
          </StatusBadge>
        ) : null}
      </div>
      <div className="mt-2.5 space-y-2">
        {displayEntries.length === 0 ? (
          <div className="flex flex-wrap items-center justify-between gap-2 rounded-card border border-dashed border-line bg-canvas/40 px-3 py-2.5">
            <span className="text-caption text-muted">{t("proxy.entry.untestedHint")}</span>
            <StatusBadge tone="neutral" dot size="sm">
              {t("proxy.states.unknown")}
            </StatusBadge>
          </div>
        ) : (
          displayEntries.map((entry) => (
            <EntryRow
              key={`${entry.platform}:${entry.key}`}
              entry={entry}
              nowMs={nowMs}
              recheckBusy={recheckBusy}
              recheckAllowed={recheckAllowed}
              onRecheck={onRecheck}
            />
          ))
        )}
      </div>
    </div>
  );
}

export default function ProxySection({
  draft,
  dirty,
  runtime,
  conflict,
  focusId,
  onReloadSaved,
  onChange,
}: Props) {
  const { t } = useTranslation();
  const notify = useNotify();
  const [nowMs, setNowMs] = useState(() => Date.now());
  const [testBusy, setTestBusy] = useState(false);
  const [testResult, setTestResult] = useState<TestOutcome | null>(null);
  const [testError, setTestError] = useState<string | null>(null);
  const [testHighlight, setTestHighlight] = useState(false);
  const highlightTimer = useRef<number | null>(null);
  const [recheckBusy, setRecheckBusy] = useState<string | null>(null);
  const [recheckError, setRecheckError] = useState<string | null>(null);
  const [refreshBusy, setRefreshBusy] = useState(false);
  const [reloadBusy, setReloadBusy] = useState(false);
  const [pasteBlocked, setPasteBlocked] = useState<ProxyUrlIssue | null>(null);

  const platforms = useMemo(() => normalizeProxyPlatforms(draft.platforms), [draft.platforms]);
  const knownPlatforms = useMemo(() => knownProxyPlatforms(draft.platforms), [draft.platforms]);
  const knownSet = useMemo(() => new Set(knownPlatforms), [knownPlatforms]);
  const unknownCount = platforms.length - knownPlatforms.length;
  // 测试结果绑定到发起测试时的草稿内容；地址或勾选一变，在途结果直接作废。
  const draftKey = `${draft.url}\u0000${platforms.join(",")}`;
  const draftKeyRef = useRef(draftKey);
  const testSeq = useRef(0);
  const recheckSeq = useRef(0);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      invalidateRequestSeq(testSeq);
      invalidateRequestSeq(recheckSeq);
      if (highlightTimer.current !== null) window.clearTimeout(highlightTimer.current);
    };
  }, []);

  useEffect(() => {
    draftKeyRef.current = draftKey;
    invalidateRequestSeq(testSeq);
    setTestBusy(false);
    setTestError(null);
    setPasteBlocked(null);
  }, [draftKey]);

  const urlCheck = checkProxyUrl(draft.enabled, draft.url);
  const urlValid = draft.url.length > 0 && urlCheck === null;
  // 粘贴拦截优先展示，二者都只显示原因码对应文案，不回显输入或粘贴的原文。
  const shownIssue = pasteBlocked ?? urlCheck?.issue ?? null;
  const issueMessage = shownIssue
    ? t(`proxy.issues.${shownIssue}`, { defaultValue: t("proxy.issues.invalid") })
    : null;

  const onUrlChange = (value: string) => {
    setPasteBlocked(null);
    onChange({ proxyUrl: value });
  };

  // 含账号密码的地址在粘贴时就地拦截：阻止写入输入框与草稿，避免把凭据原文回显或送出。
  const onUrlPaste = (event: ClipboardEvent<HTMLInputElement>) => {
    const pasted = event.clipboardData?.getData("text") ?? "";
    if (!pasted) return;
    const input = event.currentTarget;
    const start = input.selectionStart ?? draft.url.length;
    const end = input.selectionEnd ?? draft.url.length;
    const candidate = `${draft.url.slice(0, start)}${pasted}${draft.url.slice(end)}`;
    if (isCredentialProxyPaste(pasted) || isCredentialProxyPaste(candidate)) {
      event.preventDefault();
      setPasteBlocked("credentials");
      return;
    }
    setPasteBlocked(null);
  };

  const platformLabel = useCallback(
    (platform: string) => t(`platformName.${platform}`, { defaultValue: platform }),
    [t],
  );

  const onTogglePlatform = (platform: string, checked: boolean) => {
    onChange({ proxyPlatforms: toggleProxyPlatform(draft.platforms, platform, checked) });
  };

  const showTestDetails = useCallback(() => {
    document.getElementById("set-proxy-test")?.scrollIntoView({ block: "center", behavior: "smooth" });
    setTestHighlight(true);
    if (highlightTimer.current !== null) window.clearTimeout(highlightTimer.current);
    highlightTimer.current = window.setTimeout(() => {
      highlightTimer.current = null;
      setTestHighlight(false);
    }, 1600);
  }, []);

  const runTest = useCallback(async () => {
    if (!urlValid) return;
    const seq = nextRequestSeq(testSeq);
    const key = draftKeyRef.current;
    const payload = { url: draft.url, platforms: normalizeProxyPlatforms(draft.platforms) };
    setPasteBlocked(null);
    setTestError(null);
    setTestBusy(true);
    try {
      const results = await proxyTest(payload);
      if (!mountedRef.current || !isLatestRequestSeq(testSeq, seq) || draftKeyRef.current !== key) {
        return;
      }
      setTestResult({ key, results, at: Date.now() });
    } catch (err) {
      if (mountedRef.current && isLatestRequestSeq(testSeq, seq)) {
        // 最近一次请求失败：清掉旧结果，避免旧结果与新错误混在一起误导用户。
        setTestResult(null);
        setTestError(describeError(err));
        notify.error(err, t("proxy.test.failedTitle"));
      }
    } finally {
      if (isLatestRequestSeq(testSeq, seq)) setTestBusy(false);
    }
  }, [draft.platforms, draft.url, notify, t, urlValid]);

  const runRecheck = useCallback(
    async (platform?: string, targetId?: string, rowKey?: string) => {
      const key = platform
        ? rowKey
          ? `target:${rowKey}`
          : `target:${platform}:${targetId ?? ""}`
        : "all";
      const seq = nextRequestSeq(recheckSeq);
      setRecheckBusy(key);
      setRecheckError(null);
      try {
        if (platform) await proxyRecheck(platform, targetId);
        else await proxyRecheck();
      } catch (err) {
        if (mountedRef.current && isLatestRequestSeq(recheckSeq, seq)) {
          setRecheckError(describeError(err));
          notify.error(err, t("proxy.runtime.recheckFailed"));
        }
      } finally {
        if (mountedRef.current && isLatestRequestSeq(recheckSeq, seq)) setRecheckBusy(null);
      }
    },
    [notify, t],
  );

  const runRefresh = useCallback(async () => {
    setRefreshBusy(true);
    setRecheckError(null);
    try {
      await refreshProxyRuntime();
    } catch (err) {
      if (mountedRef.current) notify.error(err, t("proxy.runtime.refreshFailed"));
    } finally {
      if (mountedRef.current) setRefreshBusy(false);
    }
  }, [notify, t]);

  const retryReload = useCallback(async () => {
    setReloadBusy(true);
    try {
      await onReloadSaved();
    } catch (err) {
      notify.error(err, t("proxy.conflict.reloadFailed"));
    } finally {
      if (mountedRef.current) setReloadBusy(false);
    }
  }, [notify, onReloadSaved, t]);

  const hasCountdown = useMemo(
    () => Boolean(runtime?.entries.some((entry) => entry.nextCheckMs != null)),
    [runtime],
  );
  useEffect(() => {
    if (!hasCountdown) return;
    const tick = () => setNowMs(Date.now());
    tick();
    const timer = window.setInterval(tick, 1000);
    return () => window.clearInterval(timer);
  }, [hasCountdown, runtime]);

  const groups = useMemo(() => groupProxyEntries(runtime), [runtime]);
  const oldConnections = useMemo(
    () => (runtime ? runtime.entries.reduce((sum, entry) => sum + (entry.activeOld || 0), 0) : 0),
    [runtime],
  );

  const activeTest = testResult && testResult.key === draftKey ? testResult : null;
  const staleTest = Boolean(testResult && testResult.key !== draftKey);
  // 测试结果徽标：草稿与已保存配置一致时不再显示「未保存」；编辑后旧结果标为已过期。
  const testBadge: { label: string; tone: BadgeTone; dot: boolean } | null = testBusy
    ? { label: t("proxy.test.running"), tone: "accent", dot: true }
    : testError
      ? { label: t("proxy.test.failedTitle"), tone: "rec", dot: false }
      : activeTest
        ? dirty
          ? { label: t("proxy.test.badge"), tone: "accent", dot: true }
          : { label: t("proxy.test.badgeMatches"), tone: "neutral", dot: false }
        : staleTest
          ? { label: t("proxy.test.badgeStale"), tone: "warn", dot: false }
          : null;
  const recheckDisabledReason = !runtime
    ? undefined
    : runtime.error
      ? t("proxy.runtime.recheckSavedOnly")
      : !runtime.enabled
        ? t("proxy.runtime.recheckDisabled")
        : undefined;
  const canRecheckAll = runtime !== null && recheckDisabledReason === undefined;

  return (
    <div className="space-y-6">
      {conflict ? (
        <InlineAlert tone="warning">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="min-w-0">
              <p className="font-medium">{t("proxy.conflict.title")}</p>
              <p className="mt-0.5 text-caption leading-[17px]">{t("proxy.conflict.body")}</p>
            </div>
            <Button
              size="sm"
              variant="secondary"
              loading={reloadBusy}
              loadingLabel={t("proxy.conflict.checking")}
              disabled={reloadBusy}
              onClick={() => void retryReload()}
            >
              {t("proxy.conflict.action")}
            </Button>
          </div>
        </InlineAlert>
      ) : null}

      <ProxyPanel
        title={t("proxy.title")}
        tip={t("proxy.desc")}
        badge={
          <StatusBadge tone={dirty ? "accent" : "neutral"} size="sm" dot={dirty}>
            {dirty ? t("proxy.draft.unsaved") : t("proxy.draft.clean")}
          </StatusBadge>
        }
      >
        <div
          id="set-proxy-enabled"
          className={cx(
            "flex min-h-[52px] items-center justify-between gap-6 px-5 py-3 transition-colors",
            focusId === "set-proxy-enabled" ? "bg-accent-soft" : "hover:bg-raised/45",
          )}
        >
          <div className="flex items-center gap-1.5">
            <div className="text-body font-medium text-ink">{t("proxy.enable")}</div>
            <InfoTip content={t("proxy.enableHint")} field={t("proxy.enable")} />
          </div>
          <Switch
            checked={draft.enabled}
            onChange={(next) => onChange({ proxyEnabled: next })}
            label={t("proxy.enable")}
          />
        </div>
        <div className="bg-canvas/70 px-5 py-2.5 text-caption leading-[17px] text-muted">
          {draft.enabled ? t("proxy.enabledHint") : t("proxy.disabledHint")}
        </div>

        {/* 风险提示紧跟总开关与地址，避免首屏只看到开关而忽略自动直连暴露本机出口 IP 等影响。 */}
        <div className="px-5 py-3">
          <InlineAlert tone="warning" role="status">
            {t("proxy.risks.nearby")}
          </InlineAlert>
        </div>

        <div
          id="set-proxy-url"
          className={cx(
            "px-5 py-3.5 transition-colors",
            focusId === "set-proxy-url" ? "bg-accent-soft" : undefined,
          )}
        >
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="flex items-center gap-1.5">
              <label htmlFor="proxy-url-input" className="text-body font-medium text-ink">
                {t("proxy.address.label")}
              </label>
              <InfoTip content={t("proxy.address.hint")} field={t("proxy.address.label")} />
            </div>
            <div className="flex w-full min-w-0 items-center gap-1.5 sm:w-auto sm:min-w-[430px] sm:flex-1 sm:justify-end">
              <input
                id="proxy-url-input"
                value={draft.url}
                onChange={(event) => onUrlChange(event.target.value)}
                onPaste={onUrlPaste}
                placeholder={t("proxy.address.placeholder")}
                className={cx(
                  fieldClass("md"),
                  "min-w-0 flex-1 font-mono",
                  shownIssue ? "border-rec" : undefined,
                )}
                spellCheck={false}
                autoComplete="off"
                autoCapitalize="off"
                aria-invalid={shownIssue ? true : undefined}
                aria-describedby="proxy-url-hint"
              />
              <Button
                size="sm"
                variant="secondary"
                loading={testBusy}
                loadingLabel={t("proxy.test.running")}
                disabled={!urlValid || testBusy}
                onClick={() => void runTest()}
              >
                {t("proxy.test.action")}
              </Button>
            </div>
          </div>
          <div id="proxy-url-hint" className="mt-2 space-y-1 text-caption leading-[17px] text-muted">
            <p>{t("proxy.address.hint")}</p>
            {shownIssue && issueMessage ? (
              <p role="alert" className="font-medium text-rec">
                {issueMessage}
              </p>
            ) : null}
            {!draft.enabled && shownIssue ? (
              <p>{t("proxy.issues.disabledNote")}</p>
            ) : null}
          </div>
        </div>

        <TestOutcomeSummary
          testBusy={testBusy}
          testError={testError}
          activeTest={activeTest}
          staleTest={staleTest}
          platformCount={platforms.length}
          onShowDetails={showTestDetails}
        />
      </ProxyPanel>

      <ProxyPanel
        id="set-proxy-platforms"
        title={t("proxy.platforms.title")}
        tip={t("proxy.platforms.tip")}
        focus={focusId === "set-proxy-platforms"}
      >
        <div className="px-5 py-4">
          <div className="grid gap-2 sm:grid-cols-2">
            {PROXY_PLATFORMS.map((id) => {
              const checked = knownSet.has(id);
              return (
                <div
                  key={id}
                  className={cx(
                    "rounded-card border px-3 py-2 transition-colors",
                    checked ? "border-accent-line bg-accent-soft/40" : "border-line hover:bg-raised/45",
                  )}
                >
                  <Checkbox
                    checked={checked}
                    onCheckedChange={(next) => onTogglePlatform(id, next === true)}
                    label={platformLabel(id)}
                    description={t(PLATFORM_HINT_KEYS[id])}
                  />
                </div>
              );
            })}
          </div>
          <p className="mt-3 text-caption leading-[17px] text-muted">{t("proxy.platforms.hint")}</p>
        </div>
        {draft.enabled && knownPlatforms.length === 0 && unknownCount === 0 ? (
          <div className="px-5 py-3">
            <InlineAlert tone="warning">{t("proxy.platforms.emptyEnabled")}</InlineAlert>
          </div>
        ) : null}
        {unknownCount > 0 ? (
          <div className="px-5 py-3">
            <InlineAlert tone="warning">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span>{t("proxy.platforms.unknown", { n: unknownCount })}</span>
                <Button
                  size="sm"
                  variant="secondary"
                  onClick={() => onChange({ proxyPlatforms: knownPlatforms })}
                >
                  {t("proxy.platforms.clearUnknown")}
                </Button>
              </div>
            </InlineAlert>
          </div>
        ) : null}
      </ProxyPanel>

      <ProxyPanel
        id="set-proxy-runtime"
        title={t("proxy.runtime.title")}
        tip={t("proxy.runtime.tip")}
        focus={focusId === "set-proxy-runtime"}
        badge={
          runtime ? (
            <StatusBadge tone={runtime.enabled ? "ok" : "neutral"} dot size="sm">
              {runtime.enabled ? t("proxy.enabled") : t("proxy.disabled")}
            </StatusBadge>
          ) : null
        }
      >
        <div className="px-5 py-3.5">
          {runtime ? (
            <div className="flex flex-wrap items-center justify-between gap-3">
              <div className="min-w-0 space-y-1">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-body font-medium text-ink">{t("proxy.runtime.savedState")}</span>
                  <span className="font-mono text-meta text-faint">
                    {t("proxy.runtime.configVersion", { rev: runtime.configRevision })}
                  </span>
                </div>
                <p className="text-caption leading-[17px] text-muted">
                  {runtime.enabled
                    ? runtime.platforms.length > 0
                      ? t("proxy.runtime.enabledSummary", {
                          platforms: runtime.platforms
                            .map((id) => platformLabel(id))
                            .join(t("proxy.runtime.platformSeparator")),
                        })
                      : t("proxy.runtime.noPlatforms")
                    : t("proxy.runtime.disabledSummary")}
                </p>
              </div>
              <div className="flex shrink-0 items-center gap-1.5">
                <Button
                  size="sm"
                  variant="ghost"
                  loading={refreshBusy}
                  loadingLabel={t("proxy.runtime.refreshing")}
                  disabled={refreshBusy}
                  onClick={() => void runRefresh()}
                >
                  {t("proxy.runtime.refresh")}
                </Button>
                <Button
                  size="sm"
                  variant="secondary"
                  loading={recheckBusy === "all"}
                  loadingLabel={t("proxy.runtime.rechecking")}
                  disabled={!canRecheckAll || recheckBusy !== null}
                  title={recheckDisabledReason}
                  onClick={() => void runRecheck()}
                >
                  {t("proxy.runtime.recheckAll")}
                </Button>
              </div>
            </div>
          ) : (
            <div className="flex flex-wrap items-center justify-between gap-3">
              <p className="text-caption text-muted" role="status" aria-live="polite">
                {t("proxy.runtime.loading")}
              </p>
              <Button
                size="sm"
                variant="ghost"
                loading={refreshBusy}
                loadingLabel={t("proxy.runtime.refreshing")}
                disabled={refreshBusy}
                onClick={() => void runRefresh()}
              >
                {t("proxy.runtime.refresh")}
              </Button>
            </div>
          )}
        </div>

        {runtime?.error ? (
          <div className="px-5 py-3">
            <InlineAlert tone="error">
              <p className="font-medium">{t("proxy.runtime.errorTitle")}</p>
              <p className="mt-0.5 text-caption leading-[17px]">
                {t(`proxy.runtime.errors.${runtime.error}`, {
                  defaultValue: t("proxy.runtime.errors.unknown", { code: describeError(runtime.error) }),
                })}
              </p>
            </InlineAlert>
          </div>
        ) : null}

        {recheckError ? (
          <div className="px-5 py-3">
            <InlineAlert tone="error">{recheckError}</InlineAlert>
          </div>
        ) : null}

        {runtime && (dirty || runtime.enabled) ? (
          <div className="bg-canvas/70 px-5 py-2.5 text-caption leading-[17px] text-muted">
            {dirty ? t("proxy.runtime.dirtyIsolation") : t("proxy.runtime.recheckReadOnly")}
          </div>
        ) : null}

        {oldConnections > 0 ? (
          <div className="px-5 py-3">
            <InlineAlert tone="info">{t("proxy.runtime.oldConnections", { n: oldConnections })}</InlineAlert>
          </div>
        ) : null}

        {runtime ? (
          groups.length > 0 ? (
            groups.map((group) => (
              <RuntimeGroup
                key={group.platform}
                platform={group.platform}
                entries={group.entries}
                selected={runtime.platforms.includes(group.platform)}
                nowMs={nowMs}
                recheckBusy={recheckBusy}
                recheckAllowed={canRecheckAll}
                onRecheck={(platform, targetId, rowKey) => void runRecheck(platform, targetId, rowKey)}
              />
            ))
          ) : (
            <div className="px-5 py-4 text-caption leading-[17px] text-muted">
              {runtime.enabled ? t("proxy.runtime.noEntries") : t("proxy.runtime.disabledNoEntries")}
            </div>
          )
        ) : null}
      </ProxyPanel>

      <ProxyPanel
        id="set-proxy-test"
        title={t("proxy.test.title")}
        tip={t("proxy.test.hint")}
        focus={focusId === "set-proxy-test" || testHighlight}
        badge={
          testBadge ? (
            <StatusBadge tone={testBadge.tone} size="sm" dot={testBadge.dot}>
              {testBadge.label}
            </StatusBadge>
          ) : null
        }
      >
        {testBusy ? (
          <div
            className="flex items-center gap-2 px-5 py-4 text-caption text-muted"
            role="status"
            aria-live="polite"
          >
            <span>{t("proxy.test.inProgress")}</span>
          </div>
        ) : testError ? (
          <div className="space-y-3 px-5 py-4">
            <InlineAlert tone="error">
              <p className="font-medium">{t("proxy.test.failedTitle")}</p>
              <p className="mt-0.5 break-words wrap-anywhere text-caption leading-[17px]">{testError}</p>
            </InlineAlert>
            <Button
              size="sm"
              variant="secondary"
              disabled={!urlValid}
              onClick={() => void runTest()}
            >
              {t("proxy.test.retest")}
            </Button>
          </div>
        ) : activeTest ? (
          <>
            <div className="bg-canvas/70 px-5 py-2.5 text-caption leading-[17px] text-muted">
              {t("proxy.test.testedAt", { time: formatClockTime(activeTest.at) })}
              {platforms.length === 0 ? ` · ${t("proxy.test.addressOnly")}` : ""}
            </div>
            {activeTest.results.length === 0 ? (
              <div className="px-5 py-4 text-caption text-muted">{t("proxy.test.noResults")}</div>
            ) : (
              activeTest.results.map((result, index) => (
                <TestResultRow key={`${result.platform}:${index}`} result={result} />
              ))
            )}
            <div className="space-y-1 bg-canvas/70 px-5 py-2.5 text-caption leading-[17px] text-muted">
              <p>{t("proxy.test.hint")}</p>
              <p>{t("proxy.test.notGuaranteed")}</p>
            </div>
          </>
        ) : (
          <div className="space-y-3 px-5 py-4">
            <p className="text-caption leading-[17px] text-muted">
              {staleTest ? t("proxy.test.stale") : t("proxy.test.empty")}
            </p>
            <p className="text-caption leading-[17px] text-muted">{t("proxy.test.hint")}</p>
            <Button
              size="sm"
              variant="secondary"
              disabled={!urlValid || testBusy}
              loading={testBusy}
              loadingLabel={t("proxy.test.running")}
              onClick={() => void runTest()}
            >
              {t("proxy.test.retest")}
            </Button>
          </div>
        )}
      </ProxyPanel>

      <ProxyPanel
        id="set-proxy-risks"
        title={t("proxy.risks.title")}
        tip={t("proxy.risks.tip")}
        focus={focusId === "set-proxy-risks"}
      >
        <div className="space-y-3 px-5 py-4">
          <InlineAlert tone="warning">
            <ul className="list-disc space-y-1 pl-4">
              <li>{t("proxy.risks.directFallback")}</li>
              <li>{t("proxy.risks.localIp")}</li>
              <li>{t("proxy.risks.missedRecording")}</li>
            </ul>
          </InlineAlert>
          <ul className="list-disc space-y-1.5 pl-4 text-caption leading-[18px] text-muted">
            <li>{t("proxy.risks.plainHttp")}</li>
            <li>{t("proxy.risks.vpn")}</li>
            <li>{t("proxy.risks.existingConnections")}</li>
            <li>{t("proxy.risks.scopeBoundary")}</li>
            <li>{t("proxy.risks.noCredential")}</li>
          </ul>
        </div>
      </ProxyPanel>
    </div>
  );
}
