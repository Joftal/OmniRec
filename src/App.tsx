import { Suspense, lazy, useCallback, useEffect, useMemo, useRef, useState, type ComponentProps } from "react";
import { useTranslation } from "react-i18next";
import { motion, useReducedMotion } from "motion/react";
import { Button, IconButton, StatusBadge, cx } from "./components/ui/Controls";
import WindowControls from "./components/WindowControls";
import { ToastStack } from "./components/arc/toast-stack/toast-stack";
import { UndoToast } from "./components/arc/undo-toast/undo-toast";
import ResizeHandles from "./components/ResizeHandles";
import MonitorPage from "./features/monitor/MonitorPage";
import { MonitorPreviewCache } from "./features/monitor/roomListIndex";
import type { PageKey, SettingsSaveResult, SettingsSyncBridge } from "./features/settings/SettingsView";
import type { AccountFocusTarget } from "./features/settings/AccountSection";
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
  removedRooms,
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
  createSettingsUndoGate,
  isProxyConflictError,
  removePendingPreferenceUndoKeys,
  removeSettingsUndoKeys,
  runWhenSettingsUndoIdle,
  type SettingsUndo,
} from "./features/settings/settingsUndo.ts";
import {
  applyConfirmedSettingsPreferences,
  applyUndoSettingsResult,
  createImmediatePreferenceWriter,
  createPreferenceIntents,
  createPreferencePersistence,
  createThemeCoordinator,
} from "./features/settings/preferenceSync.ts";
import { createSettingsConfirmationTracker } from "./features/settings/settingsConfirmation.ts";
import { createAutoPlayPreferenceController } from "./features/settings/autoPlayPreference.ts";
import { UpdateCenter } from "./features/settings/UpgradeDialog";
import { useNotify } from "./lib/notify";
import { applyTheme, resolveTheme, watchSystemTheme, type ThemeMode } from "./lib/theme";
import { isLatestRequestSeq, nextRequestSeq } from "./lib/requestSequence";
import { createTabNavigator } from "./lib/tabNavigation";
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

function resolveLanguagePreference(raw: unknown): {
  preference: "system" | Language;
  resolved: Language;
} {
  if (raw === "system") return { preference: "system", resolved: detectSystemLanguage() };
  if (raw === "zh-CN" || raw === "en-US") return { preference: raw, resolved: raw };
  const resolved = detectSystemLanguage();
  return { preference: resolved, resolved };
}

function resolveThemeModePreference(raw: unknown, fallback: ThemeMode = "light"): ThemeMode {
  return raw === "light" || raw === "dark" || raw === "system" ? raw : fallback;
}

// 顶栏切换的 320ms 动画结束后写 DOM（或直接应用撤销/保存回包主题）；逻辑主题 system 由 applyTheme 解析实际明暗。
function applyThemeToDomPreference(
  mode: ThemeMode,
  origin?: { x: string; y: string },
): "light" | "dark" {
  if (
    !origin ||
    !document.startViewTransition ||
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  ) {
    return applyTheme(mode);
  }
  document.documentElement.style.setProperty("--x", origin.x);
  document.documentElement.style.setProperty("--y", origin.y);
  document.startViewTransition(() => applyTheme(mode));
  return resolveTheme(mode);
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
  // 账号页一次性定向：只由任务中心明确传入真实平台 ID 时设置，消费或离开后清除。
  const [settingsAccountFocus, setSettingsAccountFocus] = useState<AccountFocusTarget | null>(null);
  const settingsAccountFocusSeq = useRef(0);
  // 未保存状态只供离页协调器实时读取，不需要触发 App 重渲染。
  const settingsDirtyRef = useRef(false);
  // 未保存时离开设置：先默认保存，再用底部 Undo toast 给一次反悔机会。
  const [settingsUndo, setSettingsUndo] = useState<SettingsUndo | null>(null);
  // SettingsView 把保存函数注册到这里；返回保存结果（含是否仍有保存期间新增草稿）。
  const settingsSaveRef = useRef<((options?: { quiet?: boolean }) => Promise<SettingsSaveResult>) | null>(null);
  // 顶栏改主题/语言时，通知设置页同步乐观值、成功确认与失败权威回填。
  const settingsSyncRef = useRef<SettingsSyncBridge | null>(null);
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
  const [theme, setTheme] = useState<ThemeMode>(() =>
    resolveThemeModePreference(typeof document !== "undefined" ? document.documentElement.dataset.startupTheme : null),
  );
  // 同场连播在设置页与录像播放器共用同一份持久设置；播放器切换只写该字段。
  const [autoPlaySameGroup, setAutoPlaySameGroup] = useState(false);
  const autoPlaySameGroupRef = useRef(false);
  autoPlaySameGroupRef.current = autoPlaySameGroup;
  // 顶栏主题/语言的用户操作版本：撤销或持久化回包不能用旧值覆盖更新的顶栏操作。
  const preferenceIntentsRef = useRef<ReturnType<typeof createPreferenceIntents> | null>(null);
  if (!preferenceIntentsRef.current) preferenceIntentsRef.current = createPreferenceIntents();
  const preferenceIntents = preferenceIntentsRef.current;
  // 实际生效的明暗（theme=system 时取系统值），顶栏的 ThemeSwitch 只看这个。
  const [appearance, setAppearance] = useState<Theme>(() => resolveTheme(theme));
  // 统一管理顶栏 320ms 延迟应用、撤销即时应用与回包校正，保证逻辑主题、实际明暗和 DOM 一致。
  const themeCoordinatorRef = useRef<ReturnType<typeof createThemeCoordinator> | null>(null);
  if (!themeCoordinatorRef.current) {
    themeCoordinatorRef.current = createThemeCoordinator({
      initialTheme: theme,
      intents: preferenceIntents,
      setThemeState: (nextTheme, nextAppearance) => {
        setTheme(nextTheme);
        setAppearance(nextAppearance);
      },
      resolveTheme,
      applyThemeToDom: applyThemeToDomPreference,
      getAppliedDomTheme: () =>
        typeof document !== "undefined" && document.documentElement.dataset.theme === "dark"
          ? "dark"
          : "light",
      scheduleTimer: (run, delayMs) => window.setTimeout(run, delayMs),
      cancelTimer: (handle) => window.clearTimeout(handle as number),
    });
  }
  const themeCoordinator = themeCoordinatorRef.current;
  // 已落库确认快照：与设置保存/偏好协调/撤销共享，严格隔离前端乐观预览与后端确认值。
  const settingsConfirmationRef = useRef<ReturnType<typeof createSettingsConfirmationTracker> | null>(null);
  if (!settingsConfirmationRef.current) {
    settingsConfirmationRef.current = createSettingsConfirmationTracker();
  }
  const settingsConfirmation = settingsConfirmationRef.current;
  // 监控页多选后带进观看页；nonce 让同一批房间再点一次也能重新应用。
  const [watchSeed, setWatchSeed] = useState<WatchSeed | null>(null);
  // 监控页推入的“录制文件”页；null 时显示监控列表。
  const [roomFiles, setRoomFiles] = useState<RoomRecord | null>(null);
  const [taskSeed, setTaskSeed] = useState<{ roomId: string; nonce: number } | null>(null);
  const [monitorSeed, setMonitorSeed] = useState<{ roomId: string; nonce: number } | null>(null);
  const [monitorPreview] = useState(() => new MonitorPreviewCache());
  // 通知开关按事件分三类：录制、异常、登录失效。
  const notifyRef = useRef<Settings | null>(null);
  // 退出被任务拦下：null = 没有提示；[] = 任务已清空，可以安全退出。
  const [closeTasks, setCloseTasks] = useState<ActiveTask[] | null>(null);
  const [closeArmed, setCloseArmed] = useState(false);
  const [closeBusy, setCloseBusy] = useState(false);
  const prevTab = useRef<TabKey>(tab);
  // 任务页发起的异步跳转共用序号：用户再次导航或切换主 Tab 后，迟到回包不再抢回页面。
  const taskNavigationSeq = useRef(0);
  const tabRef = useRef<TabKey>(tab);
  tabRef.current = tab;
  const roomFilesRef = useRef<RoomRecord | null>(roomFiles);
  roomFilesRef.current = roomFiles;
  // 应用卸载后不再应用迟到的跨页保存/通知结果。
  const appMountedRef = useRef(true);
  useEffect(() => {
    appMountedRef.current = true;
    return () => {
      appMountedRef.current = false;
    };
  }, []);
  // 撤销在途期间延迟重入设置，等写库与副作用结束再挂载设置页，避免旧回包覆盖新页面。
  const settingsUndoGateRef = useRef<ReturnType<typeof createSettingsUndoGate> | null>(null);
  const settingsUndoGate =
    settingsUndoGateRef.current ?? (settingsUndoGateRef.current = createSettingsUndoGate());
  const tRef = useRef(t);
  tRef.current = t;
  const reportErrorRef = useRef(reportError);
  reportErrorRef.current = reportError;
  const notifyErrorRef = useRef(notify.error);
  notifyErrorRef.current = notify.error;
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
    (page: PageKey | null = null, accountPlatform?: string | null) => {
      const seq = nextRequestSeq(taskNavigationSeq);
      clearProxyEntry();
      const platform = typeof accountPlatform === "string" ? accountPlatform.trim() : "";
      const apply = () => {
        const originTab = tabRef.current;
        if (originTab !== "settings") lastTab.current = originTab;
        setSettingsPage(page);
        if (page === "account" && platform) {
          settingsAccountFocusSeq.current += 1;
          setSettingsAccountFocus({ platform, nonce: settingsAccountFocusSeq.current });
        } else {
          setSettingsAccountFocus(null);
        }
        setSettingsUndo(null);
        setTab("settings");
        tabNavigatorRef.current?.cancelPendingLeave?.();
      };
      runWhenSettingsUndoIdle({
        gate: settingsUndoGate,
        isMounted: () => appMountedRef.current,
        isCurrent: () => isLatestRequestSeq(taskNavigationSeq, seq),
        run: apply,
      });
    },
    [clearProxyEntry, settingsUndoGate],
  );
  const clearSettingsAccountFocus = useCallback(() => setSettingsAccountFocus(null), []);
  const openSettingsRef = useRef(openSettings);
  openSettingsRef.current = openSettings;

  // 打开代理设置：写入一次性页面入口并切到设置；其他页面可通过 omnirec:open-proxy 事件触发。
  const openProxySettings = useCallback(() => {
    const seq = nextRequestSeq(taskNavigationSeq);
    const apply = () => {
      try {
        window.sessionStorage.setItem(PROXY_SETTINGS_ENTRY_KEY, PROXY_SETTINGS_PAGE);
        window.localStorage.setItem(PROXY_SETTINGS_ENTRY_KEY, PROXY_SETTINGS_PAGE);
      } catch {
        // 存储异常仍通过页面参数切换。
      }
      const originTab = tabRef.current;
      if (originTab !== "settings") lastTab.current = originTab;
      setSettingsPage(PROXY_SETTINGS_PAGE_KEY);
      setSettingsAccountFocus(null);
      setSettingsUndo(null);
      setTab("settings");
      tabNavigatorRef.current?.cancelPendingLeave?.();
    };
    runWhenSettingsUndoIdle({
      gate: settingsUndoGate,
      isMounted: () => appMountedRef.current,
      isCurrent: () => isLatestRequestSeq(taskNavigationSeq, seq),
      run: apply,
    });
  }, [settingsUndoGate]);
  openProxyRef.current = openProxySettings;

  useEffect(() => {
    const handleOpenProxy = () => openProxyRef.current();
    window.addEventListener(OPEN_PROXY_EVENT, handleOpenProxy);
    return () => window.removeEventListener(OPEN_PROXY_EVENT, handleOpenProxy);
  }, []);

  const markSettingsDirty = useCallback((dirty: boolean, _changedCount: number) => {
    settingsDirtyRef.current = dirty;
  }, []);

  const registerSettingsSave = useCallback((save: ((options?: { quiet?: boolean }) => Promise<SettingsSaveResult>) | null) => {
    settingsSaveRef.current = save;
  }, []);

  const registerSettingsSync = useCallback((sync: SettingsSyncBridge | null) => {
    settingsSyncRef.current = sync;
  }, []);

  // 普通切页与全局通知的“录制文件”跳转共用同一套离页保存和导航序号保护。
  const tabNavigatorRef = useRef<ReturnType<
    typeof createTabNavigator<TabKey, RoomRecord, SettingsUndo>
  > | null>(null);
  if (!tabNavigatorRef.current) {
    tabNavigatorRef.current = createTabNavigator<TabKey, RoomRecord, SettingsUndo>({
      navSeq: taskNavigationSeq,
      isMounted: () => appMountedRef.current,
      getTab: () => tabRef.current,
      getRoomFiles: () => roomFilesRef.current,
      getSettingsDirty: () => settingsDirtyRef.current,
      saveSettings: () => settingsSaveRef.current?.({ quiet: true }) ?? null,
      onSettingsSaved: (undo, pendingDraft) => {
        if (pendingDraft) {
          // 保存期间又有新草稿：保留未保存状态，离页协调器也不会清脏或切页。
          settingsDirtyRef.current = true;
          return;
        }
        settingsDirtyRef.current = false;
        if (!appMountedRef.current) return;
        // 旧版后端无法精确绑定代理版本时快照可能为空（count=0），此时仍切页但不提供撤销。
        if (undo && undo.count > 0) setSettingsUndo(undo);
      },
      onSettingsClean: () => {
        settingsDirtyRef.current = false;
      },
      filterUndo: (undo, keys, order) => removeSettingsUndoKeys(undo, keys, order),
      clearSettingsUndo: () => {
        if (appMountedRef.current) setSettingsUndo(null);
      },
      setTab: (next) => {
        if (appMountedRef.current) setTab(next);
      },
      setRoomFiles: (room) => {
        if (appMountedRef.current) {
          roomFilesRef.current = room;
          setRoomFiles(room);
        }
      },
      preloadFilesPage: preloadRoomRecordingsPage,
      listRooms: roomsList,
      listRemovedRooms: removedRooms,
      onMissingRoomFiles: () => {
        if (appMountedRef.current) notifyErrorRef.current(tRef.current("tasks.openFilesMissing"));
      },
      onError: (err) => {
        if (appMountedRef.current) reportErrorRef.current(err);
      },
    });
  }
  const requestTab = tabNavigatorRef.current.requestTab;
  const openTaskRoomFiles = tabNavigatorRef.current.openTaskRoomFiles;

  const discardUndoKeys = useCallback((keys: readonly string[], order?: number) => {
    if (keys.length === 0) return;
    setSettingsUndo((current) => removeSettingsUndoKeys(current, keys, order));
    tabNavigatorRef.current?.discardUndoKeys(keys, order);
  }, []);

  // 顶栏/播放器等外部入口写偏好时只同步设置页预览，不提前剔除撤销：
  // 外部写入确认成功后再按写入顺序剔除撤销字段，未确认或最终失败时保留原撤销。
  const syncExternalSettings = useCallback((patch: Partial<Settings>) => {
    settingsSyncRef.current?.syncExternal(patch);
  }, []);

  const writeImmediate = useMemo(
    () => createImmediatePreferenceWriter({
      confirmation: settingsConfirmation,
      write: settingsPreferences,
      readSettings: settingsGet,
      sync: syncExternalSettings,
      reconcile: (patch) => {
        settingsSyncRef.current?.reconcileExternal(patch);
      },
      onError: (error) => reportErrorRef.current(error),
    }),
    [settingsConfirmation, syncExternalSettings],
  );

  // 主动关闭录制文件子页返回监控根列表时也推进导航序号，避免慢查询回来重新打开子页。
  const closeRoomFiles = useCallback(() => {
    nextRequestSeq(taskNavigationSeq);
    roomFilesRef.current = null;
    setRoomFiles(null);
  }, []);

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
  // 不覆盖设置页草稿或其他入口刚写入的字段；写入顺序/确认快照/失败回读统一接入协调器。
  const autoPlayControllerRef = useRef<ReturnType<typeof createAutoPlayPreferenceController> | null>(null);
  if (!autoPlayControllerRef.current) {
    autoPlayControllerRef.current = createAutoPlayPreferenceController({
      isTauri,
      getCurrent: () => autoPlaySameGroupRef.current,
      setUi: setAutoPlaySameGroup,
      syncOptimistic: (patch) => syncExternalSettings(patch),
      confirmExternal: (patch, order, options) => {
        settingsSyncRef.current?.confirmExternal(patch, order, options);
      },
      reconcileExternal: (patch) => {
        settingsSyncRef.current?.reconcileExternal(patch);
      },
      discardUndoKeys,
      write: settingsUpdate,
      read: settingsGet,
      confirmation: settingsConfirmation,
      reportError: (error) => reportErrorRef.current(error),
    });
  }
  const autoPlayController = autoPlayControllerRef.current;
  const changeAutoPlaySameGroup = useCallback(
    (next: boolean) => autoPlayController.change(next),
    [autoPlayController],
  );

  // 保存、撤销或同步回包都是更新后的权威偏好：标记就绪并让仍在途的旧读取失效。
  const acceptNoticePreferences = useCallback((settings: Settings) => {
    notifyRef.current = settings;
    proxyPrefsReadyRef.current = true;
    proxyPrefsLoaderRef.current?.accept(settings);
    proxyKickRef.current?.();
  }, []);

  // 顶栏偏好持久化：按字段隔离请求与失败，回读权威值同步回 UI、设置表单基线和在途保存。
  const preferencePersistence = useMemo(
    () =>
      createPreferencePersistence({
        writePreferences: settingsPreferences,
        readSettings: settingsGet,
        getIntentVersion: (field) => preferenceIntents.version(field),
        confirmation: settingsConfirmation,
        getKnownSettings: () => notifyRef.current,
        acceptSettings: acceptNoticePreferences,
        onExternalConfirmed: (patch, order, info) => {
          settingsSyncRef.current?.confirmExternal(patch, order, {
            supersededKeys: info?.supersededFields,
          });
          // 只有写入顺序晚于撤销所属保存的外部覆盖才剔除撤销字段；更早写入迟到回包不能剔除。
          discardUndoKeys(Object.keys(patch), order);
        },
        onSettingsAuthoritative: (patch) => {
          settingsSyncRef.current?.reconcileExternal(patch);
          if (notifyRef.current) {
            acceptNoticePreferences({ ...notifyRef.current, ...patch });
          }
        },
        onError: (error) => reportErrorRef.current(error),
        onThemeSuccess: (savedTheme, info) => {
          themeCoordinator.reconcileSavedTheme(
            resolveThemeModePreference(savedTheme),
            info.intentAtRequest,
          );
        },
        onLanguageSuccess: (savedLanguage, info) => {
          if (!info.intentUnchanged) return;
          setLanguagePreference(resolveLanguagePreference(savedLanguage).preference);
        },
        onThemeReconcile: (storedTheme, info) => {
          if (!info.intentUnchanged) return;
          themeCoordinator.commitTheme(resolveThemeModePreference(storedTheme));
        },
        onLanguageReconcile: (storedLanguage, info) => {
          if (!info.intentUnchanged) return;
          setLanguagePreference(resolveLanguagePreference(storedLanguage).preference);
        },
      }),
    [acceptNoticePreferences, discardUndoKeys, preferenceIntents, settingsConfirmation, themeCoordinator],
  );

  // 撤销刚刚的默认保存：把保存前的快照写回，并同步主题/语言与通知开关。
  const undoSettingsSave = useCallback(async () => {
    const pending = settingsUndo;
    if (!pending) return;
    if (settingsUndoGate.isBusy()) return;
    setSettingsUndo(null);
    // 同字段仍有更晚的外部偏好/播放器写入在途：撤销不能在其后再次写同键，保留“后改优先”。
    const effectiveUndo = removePendingPreferenceUndoKeys(pending, {
      theme: preferencePersistence.getLatestPendingOrder("theme"),
      language: preferencePersistence.getLatestPendingOrder("language"),
      autoPlaySameGroup: autoPlayController.getLatestPendingOrder(),
    });
    if (!effectiveUndo) return;
    const request = buildUndoSettingsUpdate(effectiveUndo);
    if (!request) return;
    const intentsAtStart = preferenceIntents.snapshot();
    const writeOrder = settingsConfirmation.nextWriteOrder();
    const snapshotStart = settingsConfirmation.beginRead();
    const release = settingsUndoGate.begin();
    try {
      const { settings: saved } = await settingsUpdate(request.patch, request.options);
      settingsConfirmation.rememberConfirmedFields(saved, Object.keys(request.patch), writeOrder);
      const result = settingsConfirmation.mergeWriteSnapshot(saved, writeOrder, snapshotStart);
      autoPlayController.applyCommitted(result.autoPlaySameGroup === true, writeOrder);
      acceptNoticePreferences(result);
      // 撤销在途若用户点过顶栏主题/语言，保留更新后的顶栏操作，不让旧撤销回包把界面和 DOM 拉回去。
      const { toastLanguage } = applyUndoSettingsResult({
        intents: preferenceIntents,
        intentsAtStart,
        resultTheme: result.theme,
        resultLanguage: result.language,
        theme: themeCoordinator,
        resolveLanguagePreference,
        applyLanguagePreference: setLanguagePreference,
        currentLanguage: () => (i18n.resolvedLanguage === "zh-CN" ? "zh-CN" : "en-US"),
      });
      refreshFfmpeg();
      notify.success(i18n.t("settings.undoDone", { lng: toastLanguage }));
    } catch (err) {
      if (isProxyConflictError(err)) {
        notify.error(i18n.t("proxy.conflict.toast"));
        return;
      }
      reportError(err);
    } finally {
      release();
    }
  }, [
    settingsUndo,
    preferenceIntents,
    themeCoordinator,
    notify,
    refreshFfmpeg,
    reportError,
    acceptNoticePreferences,
    autoPlayController,
    preferencePersistence,
    settingsConfirmation,
    settingsUndoGate,
  ]);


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
    const loader = createProxyPreferenceLoader<Settings>({
      load: (current) => settingsConfirmation.readIfCurrent(settingsGet, current),
      onLoaded: (settings) => {
        // 读取回包已按读取开始时的每键确认代次合并：读取期间的新确认优先，读取前已确认的新值可正常读到。
        notifyRef.current = settings;
        proxyPrefsReadyRef.current = true;
        if (!autoPlayController.hasUserAction()) {
          setAutoPlaySameGroup(settings.autoPlaySameGroup === true);
        }
        if (preferenceIntents.version("language") === 0) {
          setLanguagePreference(resolveLanguagePreference(settings.language).preference);
        }
        if (preferenceIntents.version("theme") === 0) {
          themeCoordinator.commitTheme(resolveThemeModePreference(settings.theme));
        }
      },
      onReady: () => proxyKickRef.current?.(),
      onError: (err) => {
        // 保留建窗时的主题，等待偏好重试成功或用户主动切换。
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
      settingsDirtyRef.current = false;
      setSettingsPage(null);
      setSettingsAccountFocus(null);
      clearProxyEntry();
    }
  }, [tab, clearProxyEntry]);

  // 离开观看页就停掉所有观看管道：不拉流、不转封装，但房间与布局留在本地。
  useEffect(() => {
    nextRequestSeq(taskNavigationSeq);
    if (prevTab.current === "watch" && tab !== "watch") void suspendViews();
    if (tab !== "watch") setImmersive(false);
    prevTab.current = tab;
  }, [tab]);

  // 跟随系统时，系统换主题要跟着换。
  useEffect(() => {
    if (theme !== "system") return;
    return watchSystemTheme(() => themeCoordinator.syncSystemTheme());
  }, [theme, themeCoordinator]);

  // 卸载时清掉还在等待的明暗扩散，避免定时器回调用在已卸载的窗口上。
  useEffect(() => () => themeCoordinator.dispose(), [themeCoordinator]);

  const persist = (patch: Preferences) => {
    const seq = nextRequestSeq(persistSeq);
    if (!isTauri()) return;
    // 字段隔离、失败回读与权威同步都在生产协调器内完成，保留真实 IPC 串行队列。
    preferencePersistence.persist(patch, seq);
  };

  // 顶栏语言切换也写回设置，免得重启后被设置里的旧值覆盖。
  const pickLanguage = (code: Language) => {
    preferenceIntents.mark("language");
    setLanguage(code);
    syncExternalSettings({ language: code });
    persist({ language: code });
  };

  // 顶栏只做明暗互换；「跟随系统」在设置里选。
  // View Transition 会把整页冻结成快照：如果图标 spring 还在跑，过渡结束的一瞬间才落到终态，看起来会抖一下。
  // 所以先让图标（260ms spring）跑完，再开始整页扩散，快照里的图标已经是终态。
  const changeTheme = (next: Theme, _variant: ThemeSwitchVariant, trigger: HTMLElement) => {
    const { left, top, width, height } = trigger.getBoundingClientRect();
    const origin = {
      x: `${left + width / 2}px`,
      y: `${top + height / 2}px`,
    };
    // 协调器记录用户主题意图、更新逻辑主题/实际明暗状态，并安排 320ms 后写 DOM。
    themeCoordinator.changeTheme(next, origin);
    // 设置页可能正开着：同步它的本地副本，保存时才不会把旧主题写回去。
    syncExternalSettings({ theme: next });
    persist({ theme: next });
  };

  const openNoticeRoom = useRef<(id: string) => void>(() => {});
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
        const { title, body, toastType, actionLabel } = formatAppNotice(
          notice,
          (key, params) => (params ? tRef.current(key, params) : tRef.current(key)),
          (value) => qualityText(value),
        );
        // 图片网络提示只在应用内显示，不为单张图片发送系统通知。
        if (notice.kind !== "image_tunnel_missing") sendSystem(title, body);
        notify.toast({
          type: toastType,
          title,
          description: body,
          ...(notice.kind === "image_tunnel_missing" && actionLabel
            ? { action: { label: actionLabel, onClick: () => openProxyRef.current() } }
            : notice.kind === "soop_access" && actionLabel && notice.roomId
            ? { action: { label: actionLabel, onClick: () => openNoticeRoom.current(notice.roomId) } }
            : {}),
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

  // 打开直播间前先核对仍存在；已移除房间给出明确引导（可直接打开其历史录制文件）。
  const openTaskRoom = useCallback(async (roomId: string, from: TabKey = "tasks") => {
    const seq = nextRequestSeq(taskNavigationSeq);
    const isCurrent = () =>
      isLatestRequestSeq(taskNavigationSeq, seq) && tabRef.current === from;
    try {
      const view = (await roomsList()).find((item) => item.room.id === roomId);
      if (!isCurrent()) return;
      if (view) {
        await requestTab("monitor", () => setMonitorSeed({ roomId, nonce: Date.now() }));
        return;
      }
      const removed = await removedRooms();
      if (!isCurrent()) return;
      const removedView = removed.find((item) => item.room.id === roomId);
      if (removedView) {
        notify.toast({
          type: "warning",
          title: t("tasks.openRoomRemoved"),
          action: {
            label: t("tasks.openFiles"),
            onClick: () => {
              void openTaskRoomFiles(roomId);
            },
          },
        });
        return;
      }
      notify.error(t("tasks.openRoomMissing"));
    } catch (err) {
      if (isCurrent()) reportError(err);
    }
  }, [notify, openTaskRoomFiles, reportError, requestTab, t]);
  useEffect(() => {
    openNoticeRoom.current = (id) => void openTaskRoom(id, tabRef.current);
  }, [openTaskRoom]);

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
            <StatusBadge size="sm" tone="warn">preview</StatusBadge>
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
                onClose={closeRoomFiles}
                autoPlaySameGroup={autoPlaySameGroup}
                onAutoPlaySameGroupChange={changeAutoPlaySameGroup}
              />
            </Suspense>
          ) : (
            <MonitorPage
              previewCache={monitorPreview}
              seed={monitorSeed}
              onSeedApplied={() => setMonitorSeed(null)}
              onOpenWatch={(ids, kind) => {
                nextRequestSeq(taskNavigationSeq);
                if (ids && ids.length > 0) setWatchSeed({ ids, nonce: Date.now(), kind });
                setTab("watch");
              }}
              onOpenRoomFiles={(room) => {
                nextRequestSeq(taskNavigationSeq);
                preloadRoomRecordingsPage();
                roomFilesRef.current = room;
                setRoomFiles(room);
              }}
              onOpenTasks={(roomId) => {
                nextRequestSeq(taskNavigationSeq);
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
              onOpenSettings={(page, platform) => openSettings(page, platform)}
              onOpenMonitor={() => {
                nextRequestSeq(taskNavigationSeq);
                setTab("monitor");
              }}
              onOpenRoom={(roomId) => void openTaskRoom(roomId)}
              onOpenRoomFiles={(roomId) => void openTaskRoomFiles(roomId)}
            />
          </Suspense>
        ) : (
          <Suspense fallback={<PageLoadingFallback />}>
            <SettingsView
              initialPage={settingsPage ?? undefined}
              accountFocus={settingsAccountFocus}
              onAccountFocusHandled={clearSettingsAccountFocus}
              onDirtyChange={markSettingsDirty}
              onRegisterSave={registerSettingsSave}
              onRegisterSync={registerSettingsSync}
              writeImmediate={writeImmediate}
              settingsConfirmation={settingsConfirmation}
              onSaveCommitted={() => tabNavigatorRef.current?.invalidatePendingUndo?.()}
              onSaved={(settings, writeOrder) => {
                autoPlayController.applyCommitted(settings.autoPlaySameGroup === true, writeOrder);
                acceptNoticePreferences(settings);
                // 只应用后端确认值；仅当同字段在途顶栏写入晚于本次保存时才保留预览，
                // 更早的顶栏写入即使回包迟到也不能压过本次已确认保存。
                const pendingThemeOrder = preferencePersistence.getLatestPendingOrder("theme");
                const pendingLanguageOrder =
                  preferencePersistence.getLatestPendingOrder("language");
                const themePending =
                  pendingThemeOrder !== null &&
                  pendingThemeOrder > writeOrder;
                const languagePending =
                  pendingLanguageOrder !== null &&
                  pendingLanguageOrder > writeOrder;
                const toastLanguage = applyConfirmedSettingsPreferences({
                  settings,
                  themePending,
                  languagePending,
                  theme: themeCoordinator,
                  resolveLanguagePreference,
                  applyLanguagePreference: setLanguagePreference,
                  currentLanguage: () =>
                    i18n.resolvedLanguage === "zh-CN" ? "zh-CN" : "en-US",
                });
                refreshFfmpeg();
                return toastLanguage;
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

      <UpdateCenter isMac={isMac} dirty={() => settingsDirtyRef.current} onTasks={() => void requestTab("tasks")} />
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
