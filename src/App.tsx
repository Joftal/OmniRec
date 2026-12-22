import { Suspense, lazy, useCallback, useEffect, useRef, useState, type ComponentProps } from "react";
import { useTranslation } from "react-i18next";
import { motion, useReducedMotion } from "motion/react";
import { Button, IconButton, cx } from "./components/ui/Controls";
import WindowControls from "./components/WindowControls";
import { ToastStack } from "./components/arc/toast-stack/toast-stack";
import { UndoToast } from "./components/arc/undo-toast/undo-toast";
import ResizeHandles from "./components/ResizeHandles";
import MonitorPage from "./features/monitor/MonitorPage";
import type { PageKey } from "./features/settings/SettingsView";
import type { WatchSeed } from "./features/watch/WatchPage";
import { detectSystemLanguage, setLanguage, setLanguagePreference, type Language } from "./i18n";
import {
  formatAppNotice,
  isAppNoticeAllowed,
  isProxyDerivedNotice,
  isProxyError,
  isProxyNoticeKind,
  OPEN_PROXY_EVENT,
  PROXY_SETTINGS_ENTRY_KEY,
  PROXY_SETTINGS_PAGE,
} from "./lib/appNoticeFormat";
import {
  connectNoticeBridge,
  createProxyNoticeCoordinator,
  createProxyPreferenceLoader,
  createSystemNotifier,
  isAppInBackground,
  resolveNoticePreferences,
  type ProxyNoticeCoordinator,
  type ProxyPreferenceLoader,
} from "./lib/appNotices";
import { qualityText } from "./lib/platformText";
import BrandWordmark from "./components/BrandWordmark";
import CloseDialog from "./features/close/CloseDialog";
import {
  activeTasks,
  closeArmQuit,
  closeCancelQuit,
  closeQuitNow,
  ffmpegStatus,
  isTauri,
  onAppNotice,
  proxyClaimNotice,
  roomsList,
  onCloseBlocked,
  settingsGet,
  settingsUpdate,
  settingsPreferences,
  type Preferences,
  type ActiveTask,
  type AppNotice,
  type RoomRecord,
  type Settings,
} from "./lib/ipc";
import { suspendViews } from "./lib/viewLifecycle";
import {
  buildUndoSettingsUpdate,
  isProxyConflictError,
  type SettingsUndo,
} from "./features/settings/settingsUndo.ts";
import { useNotify } from "./lib/notify";
import { applyTheme, watchSystemTheme, type ThemeMode } from "./lib/theme";
import { isLatestRequestSeq, nextRequestSeq } from "./lib/requestSequence";
import { ThemeSwitch, type Theme, type ThemeSwitchVariant } from "@/components/arc/theme-switch/theme-switch";

const loadWatchPage = () => import("./features/watch/WatchPage");
const WatchPage = lazy(loadWatchPage);
const loadTasksPage = () => import("./features/tasks/TasksPage");
const TasksPage = lazy(loadTasksPage);
const loadRoomRecordingsPage = () => import("./features/media/RoomRecordingsPage");
const RoomRecordingsPage = lazy(loadRoomRecordingsPage);
const loadSettingsView = () => import("./features/settings/SettingsView");
const SettingsView = lazy(loadSettingsView);

function preloadWatchPage() {
  void loadWatchPage().catch(() => undefined);
}

function preloadTasksPage() {
  void loadTasksPage().catch(() => undefined);
}

function preloadRoomRecordingsPage() {
  void loadRoomRecordingsPage().catch(() => undefined);
}

function preloadSettingsView() {
  void loadSettingsView().catch(() => undefined);
}

function PageLoadingFallback() {
  const { t } = useTranslation();
  return (
    <div
      className="flex min-h-0 flex-1 items-center justify-center p-6"
      role="status"
      aria-live="polite"
    >
      <span className="sr-only">{t("common.loading")}</span>
      <span
        aria-hidden="true"
        className="h-5 w-5 animate-spin rounded-full border-2 border-line border-t-accent motion-reduce:animate-none"
      />
    </div>
  );
}

// 从进入观看页开始计时，模块加载和布局恢复共用同一次等待。
function WatchTab(props: Omit<ComponentProps<typeof WatchPage>, "loadingFallback">) {
  const [showLoading, setShowLoading] = useState(false);
  useEffect(() => {
    const timer = window.setTimeout(() => setShowLoading(true), 200);
    return () => window.clearTimeout(timer);
  }, []);

  const fallback = showLoading ? <PageLoadingFallback /> : null;
  return (
    <Suspense fallback={fallback}>
      <WatchPage {...props} loadingFallback={fallback} />
    </Suspense>
  );
}

type TabKey = "monitor" | "watch" | "tasks" | "settings";
const PAGE_EASE: [number, number, number, number] = [0.22, 1, 0.36, 1];
const PROXY_SETTINGS_PAGE_KEY = PROXY_SETTINGS_PAGE as unknown as PageKey;

export default function App() {
  const { t, i18n } = useTranslation();
  const [tab, setTab] = useState<TabKey>("monitor");
  // 从缺失提示进入设置时落到存储页；null = 普通打开。
  const [settingsPage, setSettingsPage] = useState<PageKey | null>(null);
  const [settingsDirty, setSettingsDirty] = useState(false);
  const [settingsChangedCount, setSettingsChangedCount] = useState(0);
  const [settingsSaving, setSettingsSaving] = useState(false);
  // 未保存时离开设置：先默认保存，再用底部 Undo toast 给一次反悔机会。
  const [settingsUndo, setSettingsUndo] = useState<SettingsUndo | null>(null);
  // SettingsView 把保存函数注册到这里；返回本次保存的撤销快照，失败返回 null。
  const settingsSaveRef = useRef<((options?: { quiet?: boolean }) => Promise<SettingsUndo | null>) | null>(null);
  // 顶栏改主题/语言时，通知设置页同步本地副本，避免保存时把旧值写回。
  const settingsSyncRef = useRef<((patch: Partial<Settings>) => void) | null>(null);
  // 代理通知：监听与偏好都就绪前绝不领取，控制器负责原子领取和前后台单通道。
  const proxyPrefsReadyRef = useRef(false);
  const proxyPrefsLoaderRef = useRef<ProxyPreferenceLoader<Settings> | null>(null);
  const proxyBridgeReadyRef = useRef(false);
  const proxyKickRef = useRef<(() => void) | null>(null);
  const openProxyRef = useRef<() => void>(() => undefined);
  // 设置是常规页签，记住进入前的页面，关闭时回到那里。
  const lastTab = useRef<TabKey>("monitor");
  const [ffmpegMissing, setFfmpegMissing] = useState(false);
  const ffmpegToastShown = useRef(false);
  const ffmpegStatusSeq = useRef(0);
  const notify = useNotify();
  // 结构化代理错误已有设置页/行内状态，避免再弹一次重复 Toast；磁盘与真实账号错误不受影响。
  const reportError = useCallback(
    (err: unknown) => {
      if (isProxyError(err)) return;
      notify.error(err);
    },
    [notify],
  );
  // 观看页全屏时收起顶栏，把整块窗口让给画面。
  const [immersive, setImmersive] = useState(false);
  const persistSeq = useRef(0);
  const [theme, setTheme] = useState<ThemeMode>("light");
  // 同场连播在设置页与录像播放器共用同一份持久设置；播放器切换只写该字段。
  const [autoPlaySameGroup, setAutoPlaySameGroup] = useState(false);
  const autoPlaySameGroupRef = useRef(false);
  autoPlaySameGroupRef.current = autoPlaySameGroup;
  const autoPlaySaveSeqRef = useRef(0);
  const autoPlayWriteRef = useRef(Promise.resolve());
  // 实际生效的明暗（theme=system 时取系统值），顶栏的 ThemeSwitch 只看这个。
  const [appearance, setAppearance] = useState<Theme>("light");
  const themeTimer = useRef<number | null>(null);
  // 监控页多选后带进观看页；nonce 让同一批房间再点一次也能重新应用。
  const [watchSeed, setWatchSeed] = useState<WatchSeed | null>(null);
  // 监控页推入的“录制文件”页；null 时显示监控列表。
  const [roomFiles, setRoomFiles] = useState<RoomRecord | null>(null);
  const [taskSeed, setTaskSeed] = useState<{ roomId: string; nonce: number } | null>(null);
  const [monitorSeed, setMonitorSeed] = useState<{ roomId: string; nonce: number } | null>(null);
  // 通知开关按事件分三类：录制、异常、登录失效。
  const notifyRef = useRef<Settings | null>(null);
  // 退出被任务拦下：null = 没有提示；[] = 任务已清空，可以安全退出。
  const [closeTasks, setCloseTasks] = useState<ActiveTask[] | null>(null);
  const [closeArmed, setCloseArmed] = useState(false);
  const [closeBusy, setCloseBusy] = useState(false);
  const prevTab = useRef<TabKey>(tab);
  const reduceMotion = useReducedMotion() ?? false;
  const lang = i18n.resolvedLanguage === "zh-CN" ? "zh-CN" : "en-US";

  const clearProxyEntry = useCallback(() => {
    try {
      window.sessionStorage.removeItem(PROXY_SETTINGS_ENTRY_KEY);
      window.localStorage.removeItem(PROXY_SETTINGS_ENTRY_KEY);
    } catch {
      // 存储不可用只影响一次性页面入口。
    }
  }, []);

  const openSettings = useCallback(
    (page: PageKey | null = null) => {
      clearProxyEntry();
      if (tab !== "settings") lastTab.current = tab;
      setSettingsPage(page);
      setSettingsUndo(null);
      setTab("settings");
    },
    [tab, clearProxyEntry],
  );
  const openSettingsRef = useRef(openSettings);
  openSettingsRef.current = openSettings;

  // 打开代理设置：写入一次性页面入口并切到设置；其他页面可通过 omnirec:open-proxy 事件触发。
  const openProxySettings = useCallback(() => {
    try {
      window.sessionStorage.setItem(PROXY_SETTINGS_ENTRY_KEY, PROXY_SETTINGS_PAGE);
      window.localStorage.setItem(PROXY_SETTINGS_ENTRY_KEY, PROXY_SETTINGS_PAGE);
    } catch {
      // 存储异常仍通过页面参数切换。
    }
    if (tab !== "settings") lastTab.current = tab;
    setSettingsPage(PROXY_SETTINGS_PAGE_KEY);
    setSettingsUndo(null);
    setTab("settings");
  }, [tab]);
  openProxyRef.current = openProxySettings;

  useEffect(() => {
    const handleOpenProxy = () => openProxyRef.current();
    window.addEventListener(OPEN_PROXY_EVENT, handleOpenProxy);
    return () => window.removeEventListener(OPEN_PROXY_EVENT, handleOpenProxy);
  }, []);
  const tRef = useRef(t);
  tRef.current = t;

  const markSettingsDirty = useCallback((dirty: boolean, changedCount: number) => {
    setSettingsDirty(dirty);
    setSettingsChangedCount(changedCount);
  }, []);

  const registerSettingsSave = useCallback((save: ((options?: { quiet?: boolean }) => Promise<SettingsUndo | null>) | null) => {
    settingsSaveRef.current = save;
  }, []);

  const registerSettingsSync = useCallback((sync: ((patch: Partial<Settings>) => void) | null) => {
    settingsSyncRef.current = sync;
  }, []);

  const requestTab = useCallback(
    async (next: TabKey) => {
      if (next === tab) {
        // “录制文件”是监控 tab 的子页；再点当前 tab 应回到监控列表根级。
        if (next === "monitor" && roomFiles) setRoomFiles(null);
        return;
      }
      // 离开监控去别的 tab 时收起子页，避免下次回来还停在某个房间的录像里。
      if (tab === "monitor" && roomFiles) setRoomFiles(null);
      if (tab === "settings" && settingsDirty) {
        // 未保存就离开：默认保存，成功后才切页；失败则留在设置页由页面错误提示接管。
        if (settingsSaving) return;
        setSettingsSaving(true);
        const undo = (await settingsSaveRef.current?.({ quiet: true })) ?? null;
        setSettingsSaving(false);
        if (!undo) return;
        setSettingsDirty(false);
        setTab(next);
        // 旧版后端无法精确绑定代理版本时快照可能为空（count=0），此时仍切页但不提供撤销。
        if (undo.count > 0) setSettingsUndo(undo);
        return;
      }
      if (next === "settings") setSettingsUndo(null);
      setTab(next);
    },
    [tab, roomFiles, settingsDirty, settingsSaving, settingsChangedCount],
  );

  const dismissSettingsUndo = useCallback(() => setSettingsUndo(null), []);

  // 启动和保存设置后都重新探测一次：用户可能刚补上 ffmpeg 或换掉路径。
  const refreshFfmpeg = useCallback(() => {
    if (!isTauri()) return;
    const seq = ++ffmpegStatusSeq.current;
    void ffmpegStatus()
      .then((status) => {
        if (seq === ffmpegStatusSeq.current) setFfmpegMissing(status.path === null);
      })
      .catch(() => undefined);
  }, []);

  useEffect(() => {
    refreshFfmpeg();
  }, [refreshFfmpeg]);

  // 观看页仍按 chunk 懒加载（播放器依赖较重），但在空闲时先取回来；
  // 缩短首次进入观看页的等待时间。
  useEffect(() => {
    if (!isTauri()) return;
    type IdleWindow = Window & {
      requestIdleCallback?: (callback: () => void, options?: { timeout: number }) => number;
      cancelIdleCallback?: (handle: number) => void;
    };
    const idleWindow = window as IdleWindow;
    if (idleWindow.requestIdleCallback) {
      const handle = idleWindow.requestIdleCallback(preloadWatchPage, { timeout: 2500 });
      return () => idleWindow.cancelIdleCallback?.(handle);
    }
    const handle = window.setTimeout(preloadWatchPage, 1200);
    return () => window.clearTimeout(handle);
  }, []);

  // 播放器里的同场连播开关：只提交这一个字段，由 settings_update 在最新值上合并，
  // 不覆盖设置页草稿或其他入口刚写入的字段；快速连点时只让最后一次回包生效。
  const changeAutoPlaySameGroup = useCallback(
    async (next: boolean) => {
      const seq = ++autoPlaySaveSeqRef.current;
      const previous = autoPlaySameGroupRef.current;
      setAutoPlaySameGroup(next);
      settingsSyncRef.current?.({ autoPlaySameGroup: next });
      if (!isTauri()) return;
      try {
        // 保证连续点击按用户操作顺序写库，前一次失败不阻断下一次。
        const write = autoPlayWriteRef.current.then(() =>
          settingsUpdate({ autoPlaySameGroup: next }, { changedKeys: ["autoPlaySameGroup"] }),
        );
        autoPlayWriteRef.current = write.then(() => undefined, () => undefined);
        const { settings } = await write;
        if (seq !== autoPlaySaveSeqRef.current) return;
        setAutoPlaySameGroup(settings.autoPlaySameGroup === true);
      } catch (err) {
        if (seq !== autoPlaySaveSeqRef.current) return;
        let restored = previous;
        try {
          const fresh = await settingsGet();
          restored = fresh.autoPlaySameGroup === true;
        } catch {
          // 读取失败时退回点击前的值，避免界面与保存结果相反。
        }
        if (seq !== autoPlaySaveSeqRef.current) return;
        setAutoPlaySameGroup(restored);
        settingsSyncRef.current?.({ autoPlaySameGroup: restored });
        reportError(err);
      }
    },
    [reportError],
  );

  // 保存、撤销或同步回包都是更新后的权威偏好：标记就绪并让仍在途的旧读取失效。
  const acceptNoticePreferences = useCallback((settings: Settings) => {
    notifyRef.current = settings;
    proxyPrefsReadyRef.current = true;
    proxyPrefsLoaderRef.current?.accept(settings);
    proxyKickRef.current?.();
  }, []);

  // 撤销刚刚的默认保存：把保存前的快照写回，并同步主题/语言与通知开关。
  const undoSettingsSave = useCallback(async () => {
    const pending = settingsUndo;
    if (!pending) return;
    setSettingsUndo(null);
    const request = buildUndoSettingsUpdate(pending);
    if (!request) return;
    try {
      const { settings: result } = await settingsUpdate(request.patch, request.options);
      autoPlaySaveSeqRef.current += 1;
      setAutoPlaySameGroup(result.autoPlaySameGroup === true);
      acceptNoticePreferences(result);
      const mode = (result.theme as ThemeMode) ?? "light";
      if (mode !== theme) {
        setTheme(mode);
        setAppearance(applyTheme(mode));
      }
      const restoredLanguage =
        result.language === "system" ? detectSystemLanguage() : (result.language as Language);
      setLanguagePreference(result.language === "system" ? "system" : restoredLanguage);
      refreshFfmpeg();
      notify.success(i18n.t("settings.undoDone", { lng: restoredLanguage }));
    } catch (err) {
      if (isProxyConflictError(err)) {
        notify.error(i18n.t("proxy.conflict.toast"));
        return;
      }
      reportError(err);
    }
  }, [settingsUndo, theme, notify, refreshFfmpeg, reportError, acceptNoticePreferences]);


  // ffmpeg 缺失是持久环境问题：用一条不自动消失的顶层 warning toast 代替页面内的横条。
  // 语言切换时原地刷新同一 id 的 Toast 文案，且动作按钮走 ref 避免过时 tab 闭包。
  useEffect(() => {
    if (!ffmpegMissing) {
      notify.dismiss("ffmpeg-missing");
      ffmpegToastShown.current = false;
      return;
    }
    if (ffmpegToastShown.current) notify.dismiss("ffmpeg-missing");
    ffmpegToastShown.current = true;
    notify.toast({
      id: "ffmpeg-missing",
      type: "warning",
      title: t("app.ffmpegMissing"),
      action: {
        label: t("app.ffmpegFix"),
        onClick: () => openSettingsRef.current("storage"),
      },
      duration: Infinity,
    });
  }, [ffmpegMissing, notify, t, lang]);

  // 通知偏好由同一个加载器负责：启动读取或代理故障信号补读失败后指数退避重试，
  // 成功后通知等待中的代理摘要；保存/撤销的新偏好会立即使迟到读取失效，卸载时取消定时器。
  useEffect(() => {
    if (!isTauri()) return;
    let fallbackThemeApplied = false;
    const loader = createProxyPreferenceLoader<Settings>({
      load: settingsGet,
      onLoaded: (settings) => {
        notifyRef.current = settings;
        proxyPrefsReadyRef.current = true;
        if (autoPlaySaveSeqRef.current === 0) {
          setAutoPlaySameGroup(settings.autoPlaySameGroup === true);
        }
        setLanguagePreference(settings.language === "system" ? "system" : (settings.language as Language));
        const mode = (settings.theme as ThemeMode) ?? "light";
        setTheme(mode);
        setAppearance(applyTheme(mode));
      },
      onReady: () => proxyKickRef.current?.(),
      onError: (err) => {
        if (!proxyPrefsReadyRef.current && !fallbackThemeApplied) {
          fallbackThemeApplied = true;
          applyTheme("light");
        }
        console.warn("notice preferences unavailable", err);
      },
    });
    proxyPrefsLoaderRef.current = loader;
    return () => {
      loader.dispose();
      if (proxyPrefsLoaderRef.current === loader) proxyPrefsLoaderRef.current = null;
      proxyPrefsReadyRef.current = false;
    };
  }, []);

  // 启动时读一次性设置：语言、主题与通知开关；失败由加载器退避重试。
  // 普通通知在偏好就绪前仍按默认放行，代理事件必须等偏好加载完成。
  useEffect(() => {
    if (!isTauri()) {
      applyTheme("light");
      return;
    }
    proxyPrefsLoaderRef.current?.ensureLoaded();
  }, []);

  // 后端拦下退出后弹提示；任务清空时同一个面板切成「可以安全退出」。
  useEffect(() => {
    if (!isTauri()) return;
    const unlisteners: Array<() => void> = [];
    let alive = true;
    void onCloseBlocked((tasks) => {
      if (!alive) return;
      setCloseTasks(tasks);
    }).then((off) => (alive ? unlisteners.push(off) : off()));
    return () => {
      alive = false;
      unlisteners.forEach((off) => off());
    };
  }, []);

  const closeDialogOpen = closeTasks !== null;
  // 关闭动画期间继续展示最近一次任务快照，避免内容瞬间闪空。
  const closeSnapshotRef = useRef<ActiveTask[]>([]);
  if (closeTasks !== null) closeSnapshotRef.current = closeTasks;

  // 后端重启 / 事件漏收时兜底拉一次任务表。
  useEffect(() => {
    if (!isTauri() || !closeDialogOpen) return;
    let alive = true;
    const timer = window.setInterval(() => {
      void activeTasks().then((tasks) => { if (alive) setCloseTasks(tasks); }).catch(() => undefined);
    }, 2500);
    return () => { alive = false; window.clearInterval(timer); };
  }, [closeDialogOpen]);

  const cancelClose = () => {
    setCloseTasks(null);
    setCloseArmed(false);
    void closeCancelQuit().catch(() => undefined);
  };

  const armClose = () => {
    setCloseArmed(true);
    void closeArmQuit().catch(() => setCloseArmed(false));
  };

  const disarmClose = () => {
    setCloseArmed(false);
    void closeCancelQuit().catch(() => undefined);
  };

  const quitClose = () => {
    setCloseBusy(true);
    void closeQuitNow()
      .catch((err) => reportError(err))
      .finally(() => setCloseBusy(false));
  };

  // 离开设置就把未保存状态与一次性代理入口清掉；下次进入是干净的一页。
  useEffect(() => {
    if (tab !== "settings") {
      setSettingsDirty(false);
      setSettingsPage(null);
      clearProxyEntry();
    }
  }, [tab, clearProxyEntry]);

  // 离开观看页就停掉所有观看管道：不拉流、不转封装，但房间与布局留在本地。
  useEffect(() => {
    if (prevTab.current === "watch" && tab !== "watch") void suspendViews();
    if (tab !== "watch") setImmersive(false);
    prevTab.current = tab;
  }, [tab]);

  // 跟随系统时，系统换主题要跟着换。
  useEffect(() => {
    if (theme !== "system") return;
    return watchSystemTheme(() => setAppearance(applyTheme("system")));
  }, [theme]);

  // 卸载时清掉还在等待的明暗扩散，避免定时器回调用在已卸载的窗口上。
  useEffect(
    () => () => {
      if (themeTimer.current !== null) window.clearTimeout(themeTimer.current);
    },
    [],
  );

  const persist = (patch: Preferences) => {
    if (!isTauri()) return;
    const seq = nextRequestSeq(persistSeq);
    void settingsPreferences(patch).then((saved) => {
      // 连点语言/主题时只认最后一次请求的响应，避免旧回包把界面拉回旧值。
      if (!isLatestRequestSeq(persistSeq, seq)) return;
      acceptNoticePreferences(saved);
      if (patch.language) setLanguagePreference(saved.language as Language | "system");
    }).catch((err) => {
      if (isLatestRequestSeq(persistSeq, seq)) reportError(err);
    });
  };

  // 顶栏语言切换也写回设置，免得重启后被设置里的旧值覆盖。
  const pickLanguage = (code: Language) => {
    setLanguage(code);
    settingsSyncRef.current?.({ language: code });
    persist({ language: code });
  };

  // 顶栏只做明暗互换；「跟随系统」在设置里选。
  // View Transition 会把整页冻结成快照：如果图标 spring 还在跑，过渡结束的一瞬间才落到终态，看起来会抖一下。
  // 所以先让图标（260ms spring）跑完，再开始整页扩散，快照里的图标已经是终态。
  const changeTheme = (next: Theme, _variant: ThemeSwitchVariant, trigger: HTMLElement) => {
    if (themeTimer.current !== null) window.clearTimeout(themeTimer.current);
    const { left, top, width, height } = trigger.getBoundingClientRect();
    const x = `${left + width / 2}px`;
    const y = `${top + height / 2}px`;
    setTheme(next);
    setAppearance(next);
    // 设置页可能正开着：同步它的本地副本，保存时才不会把旧主题写回去。
    settingsSyncRef.current?.({ theme: next });
    persist({ theme: next });
    themeTimer.current = window.setTimeout(() => {
      themeTimer.current = null;
      const apply = () => {
        applyTheme(next);
      };
      if (!document.startViewTransition || window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
        apply();
        return;
      }
      document.documentElement.style.setProperty("--x", x);
      document.documentElement.style.setProperty("--y", y);
      document.startViewTransition(apply);
    }, 320);
  };

  // 录制播报：应用内 Toast 立即订阅，系统通知权限探测独立异步执行，互不阻塞。
  // 文案在前端 i18n，切语言即时生效；普通通知保持原有默认放行语义。
  // 代理事件只提示“有待领摘要”：等监听和偏好都就绪后再向后端原子领取，事件本身不展示。
  useEffect(() => {
    if (!isTauri()) return;
    let controller: ProxyNoticeCoordinator | null = null;
    let earlyProxySignal = false;
    const bridge = connectNoticeBridge<AppNotice>({
      subscribe: onAppNotice,
      onNotice: (notice, sendSystem) => {
        if (isProxyNoticeKind(notice.kind)) {
          // 信号只表示有待领摘要：偏好未就绪时交给加载器补读（失败退避重试），
          // 监听与偏好都就绪后才领取，不在事件分支直接展示。
          proxyPrefsLoaderRef.current?.ensureLoaded();
          if (proxyBridgeReadyRef.current && proxyPrefsReadyRef.current && controller) {
            void controller.notifyPending();
          } else if (!controller) {
            earlyProxySignal = true;
          }
          return;
        }
        // 同一代理故障派生的观看/录制/账号事件带代理原因码时只留行内状态。
        if (isProxyDerivedNotice(notice)) return;
        if (notice.suppress) return;
        const current = resolveNoticePreferences(notifyRef.current);
        if (!isAppNoticeAllowed(notice.kind, current)) return;
        const { title, body, toastType } = formatAppNotice(
          notice,
          (key, params) => (params ? tRef.current(key, params) : tRef.current(key)),
          (value) => qualityText(value),
        );
        sendSystem(title, body);
        notify.toast({
          type: toastType,
          title,
          description: body,
        });
      },
      requestSystemNotifier: createSystemNotifier,
      onError: (stage, err) => console.warn(`notification ${stage} unavailable`, err),
    });
    const translate = (key: string, params?: Record<string, string>) =>
      params ? tRef.current(key, params) : tRef.current(key);
    controller = createProxyNoticeCoordinator<AppNotice>({
      claim: proxyClaimNotice,
      getPreferences: () => (proxyPrefsReadyRef.current ? notifyRef.current : null),
      isBackground: () =>
        typeof document !== "undefined" && isAppInBackground(document.visibilityState),
      getSystemNotifier: () => bridge.systemReady,
      deliverToast: (notice) => {
        const formatted = formatAppNotice(notice, translate, (value) => qualityText(value));
        notify.toast({
          type: formatted.toastType,
          title: formatted.title,
          description: formatted.body,
          ...(formatted.actionLabel
            ? {
                action: {
                  label: formatted.actionLabel,
                  onClick: () => {
                    window.dispatchEvent(new CustomEvent(OPEN_PROXY_EVENT));
                  },
                },
              }
            : {}),
        });
      },
      deliverSystem: (notice, sendSystem) => {
        const formatted = formatAppNotice(notice, translate, (value) => qualityText(value));
        sendSystem(formatted.title, formatted.body);
      },
      onError: (stage, err) => console.warn(`proxy notice ${stage} unavailable`, err),
    });
    const kickProxy = () => {
      if (!proxyBridgeReadyRef.current || !proxyPrefsReadyRef.current) return;
      void controller?.notifyPending();
    };
    proxyKickRef.current = kickProxy;
    void bridge.ready.then((ready) => {
      if (!ready || proxyKickRef.current !== kickProxy) return;
      proxyBridgeReadyRef.current = true;
      kickProxy();
    });
    if (earlyProxySignal) kickProxy();
    return () => {
      proxyBridgeReadyRef.current = false;
      proxyKickRef.current = null;
      controller?.dispose();
      bridge.dispose();
    };
  }, [notify]);

  const dark = appearance === "dark";
  // macOS 用 Overlay 标题栏，红绿灯浮在自绘顶栏左侧，需要给它让位。
  const isMac = /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
  // Windows 由后端关掉原生边框，顶栏右侧自绘最小化/最大化/关闭。
  const isWin = isTauri() && /Windows/.test(navigator.userAgent);

  return (
    <>
      {/* 模态焦点陷阱只把应用主壳置 inert；Toast/UndoToast/缩放手柄留在壳外保持可交互。 */}
      <div data-app-shell="" className="flex h-full min-h-0 flex-col bg-canvas text-ink">
      {tab === "watch" && immersive ? null : (
      <header
        data-tauri-drag-region
        style={{ paddingLeft: isMac ? 78 : 14, paddingRight: isWin ? 0 : 12 }}
        className="flex h-12 shrink-0 items-stretch border-b border-line"
      >
        <div data-tauri-drag-region className="flex items-center pr-2">
          <BrandWordmark dragRegion />
        </div>

        <nav className="ml-2 flex items-stretch">
          {(
            [
              { key: "monitor", label: t("tab.monitor") },
              { key: "watch", label: t("tab.watch") },
              { key: "tasks", label: t("tab.tasks") },
            ] as Array<{ key: TabKey; label: string }>
          ).map((item) => {
            const preload = item.key === "watch" ? preloadWatchPage : item.key === "tasks" ? preloadTasksPage : undefined;
            return (
              <button
                key={item.key}
                type="button"
                onClick={() => void requestTab(item.key)}
                onPointerEnter={preload}
                onFocus={preload}
                className={cx(
                  "focus-ring relative px-3 text-body font-medium transition-colors",
                  tab === item.key ? "text-ink" : "text-muted hover:text-ink-soft",
                )}
              >
                {item.label}
                {tab === item.key ? (
                  <motion.span
                    layoutId="tab-underline"
                    className="absolute inset-x-2 bottom-0 h-[2px] rounded-t-badge bg-accent"
                    transition={reduceMotion ? { duration: 0 } : { type: "spring", stiffness: 420, damping: 36 }}
                  />
                ) : null}
              </button>
            );
          })}
        </nav>

        <div className="ml-auto flex items-center gap-1">
          {!isTauri() && (
            <span className="rounded-full bg-warn/12 px-2 py-1 text-meta text-warn">preview</span>
          )}
          <Button
            size="sm"
            variant="ghost"
            title={t("settings.language")}
            onClick={() => pickLanguage(lang === "zh-CN" ? "en-US" : "zh-CN")}
          >
            {lang === "zh-CN" ? "中" : "EN"}
          </Button>
          <ThemeSwitch
            theme={appearance}
            iconOnly
            bare
            label={dark ? t("app.themeSwitchLight") : t("app.themeSwitchDark")}
            onThemeChange={changeTheme}
          />
          <span className="inline-flex" onPointerEnter={preloadSettingsView} onFocus={preloadSettingsView}>
            <IconButton
              label={t("settings.title")}
              active={tab === "settings"}
              onClick={() => {
                if (tab === "settings") void requestTab(lastTab.current);
                else openSettings(null);
              }}
            >
              <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6" aria-hidden>
                <circle cx="12" cy="12" r="3" />
                <path d="M19.4 15a1.7 1.7 0 0 0 .34 1.87l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06A1.7 1.7 0 0 0 15 19.4a1.7 1.7 0 0 0-1 1.55V21a2 2 0 1 1-4 0v-.09A1.7 1.7 0 0 0 9 19.4a1.7 1.7 0 0 0-1.87.34l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06A1.7 1.7 0 0 0 4.6 15a1.7 1.7 0 0 0-1.55-1H3a2 2 0 1 1 0-4h.09A1.7 1.7 0 0 0 4.6 9a1.7 1.7 0 0 0-.34-1.87l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06A1.7 1.7 0 0 0 9 4.6h.09A1.7 1.7 0 0 0 10 3.05V3a2 2 0 1 1 4 0v.09A1.7 1.7 0 0 0 15 4.6a1.7 1.7 0 0 0 1.87-.34l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06A1.7 1.7 0 0 0 19.4 9v.09a1.7 1.7 0 0 0 1.55 1H21a2 2 0 1 1 0 4h-.09a1.7 1.7 0 0 0-1.51 1Z" strokeLinecap="round" strokeLinejoin="round" />
              </svg>
            </IconButton>
          </span>
          {isWin ? <WindowControls /> : null}
        </div>
      </header>
      )}



      <motion.main
        key={tab}
        initial={{ opacity: 0 }}
        animate={{ opacity: 1 }}
        transition={{ duration: reduceMotion ? 0 : 0.16, ease: PAGE_EASE }}
        className="flex min-h-0 flex-1 flex-col"
      >
        {tab === "monitor" ? (
          roomFiles ? (
            <Suspense fallback={<PageLoadingFallback />}>
              <RoomRecordingsPage
                key={roomFiles.id}
                room={roomFiles}
                onClose={() => setRoomFiles(null)}
                autoPlaySameGroup={autoPlaySameGroup}
                onAutoPlaySameGroupChange={changeAutoPlaySameGroup}
              />
            </Suspense>
          ) : (
            <MonitorPage
              seed={monitorSeed}
              onSeedApplied={() => setMonitorSeed(null)}
              onOpenWatch={(ids, kind) => {
                if (ids && ids.length > 0) setWatchSeed({ ids, nonce: Date.now(), kind });
                setTab("watch");
              }}
              onOpenRoomFiles={(room) => {
                preloadRoomRecordingsPage();
                setRoomFiles(room);
              }}
              onOpenTasks={(roomId) => {
                setTaskSeed({ roomId, nonce: Date.now() });
                setTab("tasks");
              }}
            />
          )
        ) : tab === "watch" ? (
          <WatchTab
            seed={watchSeed}
            onSeedApplied={(nonce) => setWatchSeed((current) => current?.nonce === nonce ? null : current)}
            onImmersiveChange={setImmersive}
          />
        ) : tab === "tasks" ? (
          <Suspense fallback={<PageLoadingFallback />}>
            <TasksPage
              seed={taskSeed}
              onSeedApplied={() => setTaskSeed(null)}
              onOpenSettings={(page) => openSettings(page)}
              onOpenMonitor={() => setTab("monitor")}
              onOpenRoom={(roomId) => {
                setRoomFiles(null);
                setMonitorSeed({ roomId, nonce: Date.now() });
                setTab("monitor");
              }}
              onOpenRoomFiles={async (roomId) => {
                preloadRoomRecordingsPage();
                try {
                  const view = (await roomsList()).find((item) => item.room.id === roomId);
                  if (!view) {
                    notify.error(t("tasks.openFilesMissing"));
                    return;
                  }
                  setRoomFiles(view.room);
                  setTab("monitor");
                } catch (err) {
                  reportError(err);
                }
              }}
            />
          </Suspense>
        ) : (
          <Suspense fallback={<PageLoadingFallback />}>
            <SettingsView
              initialPage={settingsPage ?? undefined}
              onDirtyChange={markSettingsDirty}
              onRegisterSave={registerSettingsSave}
              onRegisterSync={registerSettingsSync}
              onSaved={(settings) => {
                autoPlaySaveSeqRef.current += 1;
                setAutoPlaySameGroup(settings.autoPlaySameGroup === true);
                acceptNoticePreferences(settings);
                const mode = (settings.theme as ThemeMode) ?? "light";
                // 保存其他字段时不要重放主题：只在主题真的变化时应用，避免整页闪一下。
                if (mode !== theme) {
                  setTheme(mode);
                  setAppearance(applyTheme(mode));
                }
                refreshFfmpeg();
              }}
            />
          </Suspense>
        )}
      </motion.main>
      </div>

      {isWin ? <ResizeHandles /> : null}

      <CloseDialog
        open={closeDialogOpen}
        tasks={closeTasks ?? closeSnapshotRef.current}
        armed={closeArmed}
        busy={closeBusy}
        onDismiss={() => { if (closeArmed) setCloseTasks(null); else cancelClose(); }}
        onCancel={cancelClose}
        onArm={armClose}
        onDisarm={disarmClose}
        onQuitNow={quitClose}
      />

      <ToastStack position="top-center" label={t("toast.region")} />

      {/* 未保存离开时已默认保存；底部 Undo toast 给一次撤销机会，超时或关闭即保留保存结果。 */}
      <UndoToast
        open={settingsUndo !== null}
        title={t("settings.savedTitle")}
        description={
          settingsUndo
            ? settingsUndo.count === 1
              ? t("settings.savedOne")
              : t("settings.savedMany", { n: settingsUndo.count })
            : ""
        }
        actionLabel={t("settings.undo")}
        onUndo={() => void undoSettingsSave()}
        onDismiss={dismissSettingsUndo}
      />
    </>
  );
}
