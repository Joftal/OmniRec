import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import test from "node:test";
import {
  formatTaskDetailText,
  taskKindKey,
  taskKindLabel,
} from "../src/features/tasks/mergePresentation.ts";
import { validateActionRequest } from "../src/features/tasks/taskListLogic.ts";

const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), "utf8");
const zh = JSON.parse(read("src/i18n/zh-CN.json"));
const en = JSON.parse(read("src/i18n/en-US.json"));

function translator(dict) {
  return (key) => key.split(".").reduce((value, part) => value?.[part], dict) ?? key;
}

test("custom post-processing label requires exact post/custom evidence and never relabels remux or other kinds", () => {
  const tZh = translator(zh);
  const tEn = translator(en);

  assert.equal(taskKindKey({ kind: "post", detail: "custom" }), "tasks.postModeCustom");
  assert.equal(taskKindLabel(tZh, { kind: "post", detail: "custom" }), "自定义后处理");
  assert.equal(taskKindLabel(tEn, { kind: "post", detail: "custom" }), "Custom post-process");

  // 真实手动转封装仍是 remux；post 的其他模式、非精确 custom 和普通任务保持原语义。
  for (const task of [
    { kind: "remux", detail: "custom" },
    { kind: "remux", detail: null },
    { kind: "post", detail: "convert" },
    { kind: "post", detail: "source" },
    { kind: "post", detail: null },
    { kind: "post", detail: " custom" },
    { kind: "post", detail: "custom " },
    { kind: "post", detail: "CUSTOM" },
    { kind: "burn", detail: "custom" },
    { kind: "merge", detail: "custom" },
    { kind: "post", detail: "自定义后处理" },
  ]) {
    assert.equal(taskKindKey(task), task.kind === "post" ? "tasks.kindPost" : `tasks.kind${task.kind === "remux" ? "Remux" : task.kind === "burn" ? "Burn" : "Merge"}`);
  }
  assert.equal(taskKindKey(null), "tasks.kindPost");
  assert.equal(taskKindKey(undefined), "tasks.kindPost");

  assert.equal(zh.tasks.postModeCustom, "自定义后处理");
  assert.equal(en.tasks.postModeCustom, "Custom post-process");
  assert.doesNotMatch(`${zh.tasks.postModeCustom} ${en.tasks.postModeCustom}`, /转码|transcod/i);
  assert.equal(zh.tasks.kindRemux, "转封装");
  assert.equal(en.tasks.kindRemux, "Remux");
  assert.equal(zh.tasks.kindBurn, "弹幕烧录");
  assert.equal(en.tasks.kindBurn, "Danmaku burn-in");
  assert.equal(zh.tasks.kindMerge, "合并");
  assert.equal(en.tasks.kindMerge, "Merge");
  assert.equal(zh.tasks.kindPost, "后处理");
  assert.equal(en.tasks.kindPost, "Post-processing");

  // 详情中的结构化 detail 仍复用现有双语映射。
  assert.equal(formatTaskDetailText({ task: 1, kind: "post", stage: "post", detail: "custom" }, tZh, { lang: "zh-CN" }), "自定义后处理");
  assert.equal(formatTaskDetailText({ task: 1, kind: "post", stage: "post", detail: "custom" }, tEn, { lang: "en-US" }), "Custom post-process");
  assert.equal(formatTaskDetailText({ task: 1, kind: "remux", stage: "post", detail: "custom" }, tEn, { lang: "en-US" }), "Custom post-process");
});

test("custom post-processing cancel/retry protection stays on actual task kind and mode", () => {
  const customTask = {
    id: "post-custom",
    kind: "post",
    title: "自定义后处理",
    detail: "custom",
    state: "queued",
    stage: "queued",
    percent: 0,
    message: null,
    sessionId: "sess-custom",
    roomId: "room-1",
    startedAt: 1000,
    finishedAt: null,
    clipIndex: null,
    clipCount: 0,
    queue: "auto",
    queuedAt: 1000,
  };
  const run = {
    id: "session:custom",
    room: { id: "room-1", platform: "bilibili", roomKey: "1001", hostName: "主播甲", title: "测试", avatarUrl: null, isLive: true },
    mediaKind: "recording",
    state: "queued",
    stage: "queued",
    startedAt: 900,
    endedAt: null,
    failedRecently: false,
    durationMs: 1000,
    bytes: 2048,
    quality: "原画",
    videoWidth: 1920,
    videoHeight: 1080,
    specsMixed: false,
    outputMixedDimensions: null,
    clips: [],
    tasks: [customTask],
    stages: [],
    finalizeRetryReady: false,
  };
  const baseRequest = {
    kind: "cancel",
    runId: run.id,
    taskId: customTask.id,
    sessionId: customTask.sessionId,
    taskKind: customTask.kind,
    mode: "queue",
    host: "主播甲",
    title: "测试",
    platform: "bilibili",
    platformLabel: "哔哩哔哩",
    roomKey: "1001",
    kindLabel: "自定义后处理",
    lines: [],
  };
  assert.equal(validateActionRequest(baseRequest, run, null), true);
  assert.equal(validateActionRequest({ ...baseRequest, mode: "post" }, run, null), false, "queued task must not be cancelled as running mode");
  assert.equal(validateActionRequest({ ...baseRequest, taskKind: "burn" }, run, null), false, "kind mismatch rejected");
  const runningTask = { ...customTask, state: "running", stage: "postprocessing", queuedAt: null, percent: 35 };
  const runningRun = { ...run, state: "running", stage: "postprocessing", tasks: [runningTask] };
  assert.equal(validateActionRequest({ ...baseRequest, mode: "post" }, runningRun, null), true);
  assert.equal(validateActionRequest(baseRequest, runningRun, null), false, "running task must not be cancelled as queue mode");
  const retryRequest = {
    ...baseRequest,
    kind: "retry",
    mode: "post",
    taskKind: "post",
  };
  const failedTask = { ...customTask, state: "failed", stage: "failed", finishedAt: 2000 };
  const failedRun = { ...run, state: "failed", stage: "failed", tasks: [failedTask] };
  assert.equal(validateActionRequest(retryRequest, failedRun, null), true);
  assert.equal(validateActionRequest({ ...retryRequest, taskKind: "remux" }, failedRun, null), false);
});

test("task rows, cancel/retry dialogs and details reuse the unified kind label without raw mode fallback", () => {
  const tasksPage = read("src/features/tasks/TasksPage.tsx");
  const rows = read("src/features/tasks/TaskListRows.tsx");
  const drawer = read("src/features/tasks/TaskDetailDrawer.tsx");
  const presentation = read("src/features/tasks/TaskPresentation.tsx");
  const merge = read("src/features/tasks/mergePresentation.ts");
  const list = read("src/features/tasks/TaskList.tsx");
  const actions = read("src/features/tasks/TaskActions.tsx");

  assert.match(merge, /export const TASK_KIND_KEYS/);
  assert.match(merge, /export function taskKindKey/);
  assert.match(merge, /task\?\.kind === "post" && task\?\.detail === "custom"/);
  assert.match(merge, /return "tasks\.postModeCustom";/);
  assert.match(presentation, /import[\s\S]*TASK_KIND_KEYS[\s\S]*from "\.\/mergePresentation"/);
  assert.match(presentation, /export const KIND_KEYS: Record<string, string> = TASK_KIND_KEYS;/);
  assert.match(presentation, /export \{ taskKindKey, taskKindLabel \};/);
  assert.match(presentation, /export function taskDetailLabel\(/);
  assert.match(presentation, /localizedTaskDetail\(task, t, language\)/);

  assert.equal((tasksPage.match(/const kindLabel = taskKindLabel\(t, task\);/g) ?? []).length, 2);
  assert.match(tasksPage, /const kindLabel = taskKindLabel\(t, task\);/);
  assert.doesNotMatch(tasksPage, /t\(KIND_KEYS\[task\.kind\]/);
  assert.match(tasksPage, /taskKind === "post"|task\.kind !== request\.taskKind|validateActionRequest\(request, run, recording\)/);

  assert.match(rows, /const kindLabel = task \? taskKindLabel\(t, task\) : t\("tasks\.stateQueued"\);/);
  assert.match(rows, /taskDetailLabel\(t, language, task\)/);
  assert.match(rows, /detailLabel !== kindLabel \? detailLabel : null/);
  assert.doesNotMatch(rows, /KIND_KEYS\[task\.kind\]/);
  assert.match(rows, /onOpenSettings\("account", platform \?\? undefined\)/);

  assert.match(drawer, /const kindLabel = taskKindLabel\(t, task\);/);
  assert.match(drawer, /const duplicateCustomDetail =\s*\(task\.kind === "post" \|\| task\.kind === "remux"\) &&\s*\(task\.detail === "custom" \|\| task\.detail === "convert" \|\| task\.detail === "source"\) &&\s*!task\.message;/);
  assert.doesNotMatch(drawer, /KIND_KEYS\[task\.kind\]/);

  // 普通筛选仍按 task.kind 列出通用类型；确认框使用 request.kindLabel。
  const logic = read("src/features/tasks/taskListLogic.ts");
  assert.match(list, /KIND_KEYS\[kind\]/);
  assert.match(logic, /confirmCancelTitle[\s\S]*request\.kindLabel/);
  assert.match(logic, /confirmCancelPostDesc[\s\S]*request\.kindLabel/);
  assert.match(actions, /taskActionCopy\(t, request\)/);
});

test("account focus reuses AccountSection PLATFORM_SPECS without a separate platform whitelist", () => {
  const account = read("src/features/settings/AccountSection.tsx");
  const app = read("src/App.tsx");
  const settings = read("src/features/settings/SettingsView.tsx");
  assert.equal(existsSync(new URL("../src/features/settings/accountFocus.ts", import.meta.url)), false);
  assert.equal(existsSync(new URL("../src/features/settings/accountPlatforms.ts", import.meta.url)), false);
  assert.match(account, /export type AccountFocusTarget = \{ platform: string; nonce: number \};/);
  assert.match(account, /const PLATFORM_SPECS: readonly PlatformSpec\[\] = \[/);
  assert.match(account, /const rawPlatform = accountFocus\.platform\.trim\(\);/);
  assert.match(account, /const platform = PLATFORM_SPECS\.find\(\(spec\) => spec\.id === rawPlatform\)\?\.id \?\? null;/);
  // App 只携带字符串目标，不复制平台清单也不引入账号组件运行时依赖。
  assert.match(app, /import type \{ AccountFocusTarget \} from "\.\/features\/settings\/AccountSection";/);
  assert.doesNotMatch(app, /normalizeAccountFocusPlatform|ACCOUNT_PLATFORM_SPECS|PLATFORM_SPECS/);
  assert.match(app, /const platform = typeof accountPlatform === "string" \? accountPlatform\.trim\(\) : "";/);
  assert.match(settings, /import AccountSection, \{ type AccountFocusTarget \} from "\.\/AccountSection";/);
});

test("account entries forward real platform through TasksPage, App, SettingsView and AccountSection", () => {
  const app = read("src/App.tsx");
  const settings = read("src/features/settings/SettingsView.tsx");
  const account = read("src/features/settings/AccountSection.tsx");
  const tasksPage = read("src/features/tasks/TasksPage.tsx");
  const taskList = read("src/features/tasks/TaskList.tsx");
  const rows = read("src/features/tasks/TaskListRows.tsx");
  const overview = read("src/features/tasks/PlatformOverview.tsx");
  const drawer = read("src/features/tasks/PlatformOverviewDrawer.tsx");

  // 任务中心两个入口都取真实平台 ID，并在离开 TasksPage 前再次按 center.platforms 校验。
  assert.match(drawer, /onOpenAccount: \(platform: string\) => void;/);
  assert.match(drawer, /onOpenAccount\(row\.id\);/);
  assert.match(overview, /onOpenAccount: \(platform: string\) => void;/);
  assert.match(tasksPage, /onOpenSettings\?: \(page: "account" \| "storage" \| "system", platform\?: string\) => void;/);
  assert.match(tasksPage, /const valid = normalizePlatformFilter\(platform, centerRef\.current\);/);
  assert.match(tasksPage, /onOpenSettings\?\.\(page, valid \?\? undefined\);/);
  assert.match(tasksPage, /onOpenAccount=\{\(platform\) => openSettingsFromTasks\("account", platform\)\}/);
  assert.match(tasksPage, /onOpenSettings=\{openSettingsFromTasks\}/);
  assert.match(taskList, /onOpenSettings: \(page: "account" \| "storage" \| "system", platform\?: string\) => void;/);
  assert.match(rows, /onOpenSettings: \(page: "account" \| "storage" \| "system", platform\?: string\) => void;/);
  assert.match(rows, /incident\.action === "open_account" && accountAllowed[\s\S]*onOpenSettings\("account", platform \?\? undefined\)/);
  assert.match(rows, /incident\.action === "open_storage"[\s\S]*onOpenSettings\("storage"\)/);

  // App 仅对账号页携带有效平台，使用递增 nonce；普通设置入口、其他页和离开设置都会清掉旧定向。
  assert.match(app, /const \[settingsAccountFocus, setSettingsAccountFocus\] = useState<AccountFocusTarget \| null>\(null\);/);
  assert.match(app, /const settingsAccountFocusSeq = useRef\(0\);/);
  assert.match(app, /\(page: PageKey \| null = null, accountPlatform\?: string \| null\) => \{/);
  assert.match(app, /const platform = typeof accountPlatform === "string" \? accountPlatform\.trim\(\) : "";/);
  assert.match(app, /if \(page === "account" && platform\) \{\s*settingsAccountFocusSeq\.current \+= 1;\s*setSettingsAccountFocus\(\{ platform, nonce: settingsAccountFocusSeq\.current \}\);\s*\} else \{\s*setSettingsAccountFocus\(null\);\s*\}/);
  assert.match(app, /const clearSettingsAccountFocus = useCallback\(\(\) => setSettingsAccountFocus\(null\), \[\]\);/);
  assert.match(app, /setSettingsAccountFocus\(null\);\s*setSettingsUndo\(null\);\s*setTab\("settings"\);/);
  assert.match(app, /if \(tab !== "settings"\) \{\s*settingsDirtyRef\.current = false;\s*setSettingsPage\(null\);\s*setSettingsAccountFocus\(null\);\s*clearProxyEntry\(\);\s*\}/);
  assert.match(app, /onOpenSettings=\{\(page, platform\) => openSettings\(page, platform\)\}/);
  assert.match(app, /<SettingsView[\s\S]*?accountFocus=\{settingsAccountFocus\}[\s\S]*?onAccountFocusHandled=\{clearSettingsAccountFocus\}/);

  // SettingsView 负责切回账号页、清搜索、离开账号页时清定向，并把目标传给 AccountSection。
  assert.match(settings, /accountFocus\?: AccountFocusTarget \| null;/);
  assert.match(settings, /onAccountFocusHandled\?: \(\) => void;/);
  assert.match(settings, /if \(!accountFocus\) return;\s*setPage\("account"\);\s*setQuery\(""\);\s*setFocusId\(null\);/);
  assert.match(settings, /const previousSettingsPageRef = useRef\(page\);/);
  assert.match(settings, /if \(previous === "account" && page !== "account"\) onAccountFocusHandled\?\.\(\);/);
  assert.match(settings, /<AccountSection\s+accountFocus=\{accountFocus\}\s+onAccountFocusHandled=\{onAccountFocusHandled\}\s*\/>/);

  // AccountSection 只消费一次定向：等卡片就绪后滚动、聚焦、显示现有强调环，随后清掉父级目标。
  assert.match(account, /accountFocus\?: AccountFocusTarget \| null;/);
  assert.match(account, /const handledAccountFocusRef = useRef<string \| null>\(null\);/);
  assert.match(account, /if \(handledAccountFocusRef\.current === accountFocusKey\) return;\s*if \(items === null\) return;\s*handledAccountFocusRef\.current = accountFocusKey;/);
  assert.match(account, /const rawPlatform = accountFocus\.platform\.trim\(\);/);
  assert.match(account, /const platform = PLATFORM_SPECS\.find\(\(spec\) => spec\.id === rawPlatform\)\?\.id \?\? null;/);
  assert.match(account, /setHighlightAccount\(\{ platform, nonce: accountFocus\.nonce \}\);\s*onAccountFocusHandled\?\.\(\);/);
  assert.match(account, /node\.focus\(\{ preventScroll: true \}\);/);
  assert.match(account, /node\.scrollIntoView\(\{ block: "center", behavior: "smooth" \}\);/);
  assert.match(account, /const timer = window\.setTimeout\([\s\S]*?\}, 1600\);/);
  assert.equal((account.match(/\{\.\.\.cardFocusProps\}/g) ?? []).length, 2);
  assert.equal((account.match(/highlighted && "ring-2 ring-accent"/g) ?? []).length, 2);
  assert.match(account, /id: `account-platform-\$\{spec\.id\}`/);
  assert.match(account, /"data-account-platform": spec\.id/);
  assert.match(account, /tabIndex: -1,/);
  assert.match(account, /"aria-label": name,/);
  assert.doesNotMatch(account, /cardAccessibleName/);
  assert.doesNotMatch(account, /tabIndex: highlighted/);

  const focusStart = account.indexOf("// 定向只消费一次");
  const focusEnd = account.indexOf("if (!isTauri()) return null;", focusStart);
  assert.ok(focusStart > 0 && focusEnd > focusStart);
  const focusBlock = account.slice(focusStart, focusEnd);
  assert.match(focusBlock, /useEffect\(\(\) => \{\s*if \(!highlightAccount\) return;/);
  assert.match(focusBlock, /\[accountFocus, accountFocusKey, items, onAccountFocusHandled\]/);
  assert.doesNotMatch(focusBlock, /openAuthModal|qrStart|qrPoll|credentialSave|credentialsList|setModalPlatform|setModalOpen|setQuery|setFilter/);
});

test("CloseDialog localizes post modes, hides raw mode enums, preserves quality/free text and stays lightweight", () => {
  const close = read("src/features/close/CloseDialog.tsx");

  // 主包只保留轻量文案映射，不引入任务中心展示/详情模块。
  assert.match(close, /import \{ qualityText \} from "\.\.\/\.\.\/lib\/platformText";/);
  assert.doesNotMatch(close, /mergePresentation|TaskPresentation|TaskList|TasksPage|features\/tasks/);

  assert.match(close, /const POST_MODE_KEY: Record<string, string> = \{\s*source: "tasks\.postModeSource",\s*convert: "tasks\.postModeConvert",\s*custom: "tasks\.postModeCustom",\s*\};/);
  for (const [kind, key] of [
    ["record", "close.kindRecord"],
    ["remux", "close.kindRemux"],
    ["merge", "close.kindMerge"],
    ["danmaku", "close.kindDanmaku"],
    ["burn", "close.kindBurn"],
    ["finalize", "tasks.kindFinalize"],
  ]) {
    assert.match(close, new RegExp(`${kind}: "${key.replace(".", "\\.")}"`));
  }
  assert.match(close, /function postModeKey\(detail: string \| null \| undefined\): string \| null \{[\s\S]*?const raw = typeof detail === "string" \? detail\.trim\(\) : "";[\s\S]*?Object\.prototype\.hasOwnProperty\.call\(POST_MODE_KEY, raw\)/);
  assert.match(close, /function closeTaskKindKey\(task: Pick<ActiveTask, "kind" \| "detail">\): string \{[\s\S]*?if \(task\.kind === "post"\) return postModeKey\(task\.detail\) \?\? "tasks\.kindPost";[\s\S]*?return KIND_KEY\[task\.kind\] \?\? "close\.kindTask";/);
  assert.match(close, /function closeTaskDetail\(task: Pick<ActiveTask, "kind" \| "detail">\): string \| null \{[\s\S]*?if \(\(task\.kind === "post" \|\| task\.kind === "remux"\) && postModeKey\(detail\)\) \{\s*return null;\s*\}[\s\S]*?return qualityText\(detail\);/);
  assert.match(close, /\{t\(closeTaskKindKey\(task\)\)\}/);
  assert.match(close, /const detail = closeTaskDetail\(task\);/);
  assert.doesNotMatch(close, /t\(KIND_KEY\[task\.kind\] \?\? "close\.kindTask"\)/);
  assert.doesNotMatch(close, /qualityText\(task\.detail\)/);
  assert.doesNotMatch(close, /t\(task\.detail\)|\{task\.detail\}/);

  // 现有中英文键值满足类型展示：post + custom 显示自定义后处理，source/convert 本地化，remux 保持原义。
  assert.equal(zh.tasks.postModeCustom, "自定义后处理");
  assert.equal(en.tasks.postModeCustom, "Custom post-process");
  assert.equal(zh.tasks.postModeSource, "源封装");
  assert.equal(en.tasks.postModeSource, "Source container");
  assert.equal(zh.tasks.postModeConvert, "转封装");
  assert.equal(en.tasks.postModeConvert, "Remux");
  assert.equal(zh.tasks.kindPost, "后处理");
  assert.equal(en.tasks.kindPost, "Post-processing");
  assert.equal(zh.close.kindRemux, "转 MP4");
  assert.equal(en.close.kindRemux, "Remux");
  assert.equal(typeof zh.tasks.kindFinalize, "string");
  assert.equal(typeof en.tasks.kindFinalize, "string");
  assert.equal(typeof zh.close.kindTask, "string");
  assert.equal(typeof en.close.kindTask, "string");

  // 保留现有退出取消/自动退出等待流程，不引入登录或自动操作。
  assert.match(close, /<Dialog open=\{open\} onOpenChange=/);
  assert.match(close, /close\.autoQuit/);
  assert.match(close, /close\.cancel/);
  assert.match(close, /close\.waitQuit/);
  assert.match(close, /close\.armed/);
  assert.match(close, /close\.quitNow/);
  assert.match(close, /close\.quitting/);
  assert.match(close, /close\.readyTitle/);
});
