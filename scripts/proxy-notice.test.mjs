import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { createInstance } from "i18next";
import {
  chooseProxyNoticeChannel,
  formatAppNotice,
  formatProxyNotice,
  isAppNoticeAllowed,
  isProxyDerivedNotice,
  isProxyError,
  isProxyNoticeKind,
  normalizeProxyPlatforms,
  PROXY_NOTICE_KIND,
  OPEN_PROXY_EVENT,
  PROXY_SETTINGS_ENTRY_KEY,
  PROXY_SETTINGS_PAGE,
} from "../src/lib/appNoticeFormat.ts";
import {
  connectNoticeBridge,
  createProxyNoticeCoordinator,
  DEFAULT_NOTICE_PREFS,
  isAppInBackground,
  resolveNoticePreferences,
} from "../src/lib/appNotices.ts";

function projectTranslation(lang) {
  return JSON.parse(readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url), "utf8"));
}

function flattenKeys(value, prefix = "", out = new Set()) {
  for (const [key, child] of Object.entries(value)) {
    const next = prefix ? `${prefix}.${key}` : key;
    if (child && typeof child === "object" && !Array.isArray(child)) flattenKeys(child, next, out);
    else out.add(next);
  }
  return out;
}

async function translator(lang) {
  const translation = projectTranslation(lang);
  const i18n = createInstance();
  await i18n.init({ lng: lang, resources: { [lang]: { translation } } });
  return (key, params) => i18n.t(key, params);
}

function notice(overrides = {}) {
  return {
    kind: PROXY_NOTICE_KIND,
    roomId: "",
    hostName: "",
    detail: null,
    suppress: false,
    incidentId: "inc-1",
    platforms: ["douyu", "douyin"],
    purposes: ["room", "media"],
    waitingCount: 2,
    code: "proxy_unavailable",
    ...overrides,
  };
}

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

test("project translations localize the proxy summary in both locales", async () => {
  const zhKeys = flattenKeys(projectTranslation("zh-CN"));
  const enKeys = flattenKeys(projectTranslation("en-US"));
  assert.deepEqual([...zhKeys].sort(), [...enKeys].sort());
  for (const key of [
    "notice.proxyUnavailable.title",
    "notice.proxyUnavailable.body",
    "notice.proxyUnavailable.bodyNoWaiting",
    "notice.proxyUnavailable.openSettings",
    "notice.proxyUnavailable.listSeparator",
    "notice.proxyUnavailable.unknownPlatform",
  ]) {
    assert.ok(zhKeys.has(key), `zh-CN missing ${key}`);
    assert.ok(enKeys.has(key), `en-US missing ${key}`);
  }

  for (const [lang, expectedPlatforms, expectedAction, expectedWaiting] of [
    ["zh-CN", "斗鱼、抖音、虎牙", "查看代理设置", "2 路录制正在等待网络"],
    ["en-US", "Douyu, Douyin, Huya", "Open proxy settings", "Recordings waiting for the network: 2"],
  ]) {
    const tr = await translator(lang);
    const formatted = formatAppNotice(
      notice({ platforms: ["douyu", "douyin", "DOUYU", "huya"], waitingCount: 2 }),
      tr,
    );
    assert.equal(formatted.toastType, "error");
    assert.ok(formatted.title.includes(expectedPlatforms), formatted.title);
    assert.ok(formatted.body.includes(expectedWaiting), formatted.body);
    assert.equal(formatted.actionLabel, expectedAction);
    assert.deepEqual(formatted, formatProxyNotice(notice({ platforms: ["douyu", "douyin", "DOUYU", "huya"] }), tr));

    const noWaiting = formatAppNotice(notice({ waitingCount: 0 }), tr);
    assert.equal(noWaiting.actionLabel, expectedAction);
    assert.ok(!noWaiting.body.includes("0"), noWaiting.body);
    assert.ok(!/waiting for the network|路录制正在等待/.test(noWaiting.body), noWaiting.body);

    const unknown = formatAppNotice(
      notice({ platforms: [], waitingCount: undefined }),
      tr,
    );
    assert.ok(unknown.title.length > 0);
    assert.deepEqual(formatAppNotice(notice({ platforms: ["custom"] }), tr).title.includes("custom"), true);
  }

  assert.deepEqual(normalizeProxyPlatforms([" Douyu ", "douyu", "", "DOUYIN"]), ["douyu", "douyin"]);
  assert.equal(isProxyNoticeKind("proxy_unavailable"), true);
  assert.equal(isProxyNoticeKind("view_failed"), false);

  // 偏好：代理汇总归异常通知；原有录制/账号分类不变。
  assert.equal(
    isAppNoticeAllowed(PROXY_NOTICE_KIND, { notifyEnabled: false, notifyError: true, notifyAuth: false }),
    true,
  );
  assert.equal(
    isAppNoticeAllowed(PROXY_NOTICE_KIND, { notifyEnabled: true, notifyError: false, notifyAuth: true }),
    false,
  );
  assert.equal(
    isAppNoticeAllowed("started", { notifyEnabled: true, notifyError: false, notifyAuth: false }),
    true,
  );
  assert.equal(
    isAppNoticeAllowed("credential_expired", { notifyEnabled: false, notifyError: false, notifyAuth: true }),
    true,
  );

  // 结构化代理原因码只拦同源派生通知，磁盘与真实账号失效仍按原规则。
  assert.equal(isProxyDerivedNotice({ kind: "view_failed", code: "proxy_unavailable" }), true);
  assert.equal(isProxyDerivedNotice({ kind: "failed", code: "proxy_config" }), true);
  assert.equal(isProxyDerivedNotice({ kind: "credential_expired", code: "proxy_stale" }), true);
  assert.equal(isProxyDerivedNotice({ kind: "credential_expired", code: null }), false);
  assert.equal(isProxyDerivedNotice({ kind: "disk_full", code: "proxy_config" }), false);
  assert.equal(isProxyDerivedNotice({ kind: "failed" }), false);
  assert.equal(isProxyError({ code: "proxy_unavailable", message: "x" }), true);
  assert.equal(isProxyError({ code: "io", message: "x" }), false);
  assert.equal(isProxyError("proxy_unavailable"), false);
  assert.equal(chooseProxyNoticeChannel(false), "toast");
  assert.equal(chooseProxyNoticeChannel(true), "system");
  assert.equal(isAppInBackground("hidden"), true);
  assert.equal(isAppInBackground("visible"), false);
});

test("notice bridge exposes subscription and permission readiness without blocking", async () => {
  const subscribeGate = deferred();
  const permissionGate = deferred();
  const order = [];
  const received = [];
  const errors = [];
  let deliver = null;
  let offCalls = 0;
  const bridge = connectNoticeBridge({
    subscribe: (handler) => {
      order.push("subscribe");
      deliver = handler;
      return subscribeGate.promise;
    },
    onNotice: (item, sendSystem) => {
      received.push(item);
      sendSystem("title", "body");
    },
    requestSystemNotifier: () => {
      order.push("permission");
      return permissionGate.promise;
    },
    onError: (stage, err) => errors.push([stage, err.message]),
  });
  assert.deepEqual(order, ["subscribe", "permission"]);
  let readySeen;
  void bridge.ready.then((value) => {
    readySeen = value;
  });
  await Promise.resolve();
  assert.equal(readySeen, undefined, "监听注册完成前 ready 不应提前放行");

  // 权限尚未返回时应用内通知仍然即时可用。
  deliver({ kind: "disk_full", hostName: "h", suppress: false });
  assert.equal(received.length, 1);

  subscribeGate.resolve(() => {
    offCalls += 1;
  });
  assert.equal(await bridge.ready, true);
  assert.equal(readySeen, true);

  const sent = [];
  permissionGate.resolve((title, body) => sent.push([title, body]));
  const notifier = await bridge.systemReady;
  assert.equal(typeof notifier, "function");
  deliver({ kind: "started", hostName: "h2", suppress: false });
  assert.equal(received.length, 2);
  assert.deepEqual(sent, [["title", "body"]]);

  bridge.dispose();
  assert.equal(offCalls, 1);

  // 权限失败只降级系统通道，ready 与订阅仍成立。
  const errors2 = [];
  const bridgeDenied = connectNoticeBridge({
    subscribe: async () => () => undefined,
    onNotice: () => undefined,
    requestSystemNotifier: () => Promise.reject(new Error("denied")),
    onError: (stage, err) => errors2.push([stage, err.message]),
  });
  assert.equal(await bridgeDenied.ready, true);
  assert.equal(await bridgeDenied.systemReady, null);
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.deepEqual(errors2, [["permission", "denied"]]);
  bridgeDenied.dispose();

  // 订阅失败：ready=false 且不阻塞权限流程。
  const errors3 = [];
  const bridgeSubFailed = connectNoticeBridge({
    subscribe: () => Promise.reject(new Error("no listener")),
    onNotice: () => undefined,
    requestSystemNotifier: async () => null,
    onError: (stage, err) => errors3.push([stage, err.message]),
  });
  assert.equal(await bridgeSubFailed.ready, false);
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.ok(errors3.some(([stage, message]) => stage === "subscribe" && message === "no listener"));
  bridgeSubFailed.dispose();

  // 提前销毁：迟到的订阅返回会被立即注销。
  const lateGate = deferred();
  let lateOff = 0;
  const bridgeDisposed = connectNoticeBridge({
    subscribe: () => lateGate.promise,
    onNotice: () => undefined,
    requestSystemNotifier: () => new Promise(() => undefined),
  });
  bridgeDisposed.dispose();
  lateGate.resolve(() => {
    lateOff += 1;
  });
  assert.equal(await bridgeDisposed.ready, false);
  await Promise.resolve();
  assert.equal(lateOff, 1);
  assert.equal(await bridgeDisposed.systemReady, null);

  assert.deepEqual(resolveNoticePreferences(null), DEFAULT_NOTICE_PREFS);
  assert.equal(resolveNoticePreferences(null).notifyError, true);
});

test("proxy coordinator uses a single channel for foreground and background", async () => {
  for (const background of [false, true]) {
    let prefs = { notifyEnabled: true, notifyError: true, notifyAuth: true };
    let claimCalls = 0;
    let systemCalls = 0;
    let pending = notice();
    const toasts = [];
    const systems = [];
    const systemNotifier = (title, body) => systems.push(["sent", title, body]);
    const controller = createProxyNoticeCoordinator({
      claim: async () => {
        claimCalls += 1;
        const result = pending;
        pending = null;
        return result;
      },
      getPreferences: () => prefs,
      isBackground: () => background,
      getSystemNotifier: async () => {
        systemCalls += 1;
        return systemNotifier;
      },
      deliverToast: (item) => toasts.push(item),
      deliverSystem: (item, send) => send("T", item.incidentId),
    });
    await controller.notifyPending();
    assert.equal(claimCalls, 1);
    if (background) {
      assert.equal(toasts.length, 0, "后台不应弹应用内 Toast");
      assert.equal(systems.length, 1, "后台只尝试一次系统通知");
      assert.equal(systemCalls, 1);
      assert.deepEqual(systems[0], ["sent", "T", "inc-1"]);
    } else {
      assert.equal(toasts.length, 1, "前台只发一条应用内 Toast");
      assert.equal(toasts[0].incidentId, "inc-1");
      assert.equal(systems.length, 0, "前台不走系统通知");
      assert.equal(systemCalls, 0);
    }
    controller.dispose();
  }
});

test("proxy coordinator waits for loaded preferences and consumes silently when notifyError is off", async () => {
  let prefs = null;
  let claimCalls = 0;
  let current = notice({ incidentId: "inc-prefs" });
  const toasts = [];
  const controller = createProxyNoticeCoordinator({
    claim: async () => {
      claimCalls += 1;
      return current;
    },
    getPreferences: () => prefs,
    isBackground: () => false,
    getSystemNotifier: async () => null,
    deliverToast: (item) => toasts.push(item),
    deliverSystem: () => undefined,
  });

  await controller.notifyPending();
  assert.equal(claimCalls, 0, "偏好未加载不得领取");
  assert.equal(controller.pending, true);

  prefs = { notifyEnabled: true, notifyError: false, notifyAuth: true };
  await controller.notifyPending();
  assert.equal(claimCalls, 1, "关闭异常通知时仍让后端标记本轮不发送");
  assert.equal(toasts.length, 0);

  // 重新开启不补发：即使后端再次返回同一事件，前端也去重。
  prefs = { notifyEnabled: true, notifyError: true, notifyAuth: true };
  await controller.notifyPending();
  assert.equal(claimCalls, 2);
  assert.equal(toasts.length, 0);

  // 新一轮故障（新事件 ID）正常交付一次。
  current = notice({ incidentId: "inc-next" });
  await controller.notifyPending();
  assert.equal(toasts.length, 1);
  assert.equal(toasts[0].incidentId, "inc-next");
  controller.dispose();
});

test("proxy coordinator keeps background state when system permission is unavailable", async () => {
  let claimCalls = 0;
  let toasts = 0;
  let systems = 0;
  let permissionChecks = 0;
  const controller = createProxyNoticeCoordinator({
    claim: async () => {
      claimCalls += 1;
      return claimCalls === 1 ? notice() : null;
    },
    getPreferences: () => ({ notifyEnabled: true, notifyError: true, notifyAuth: true }),
    isBackground: () => true,
    getSystemNotifier: async () => {
      permissionChecks += 1;
      return null;
    },
    deliverToast: () => {
      toasts += 1;
    },
    deliverSystem: () => {
      systems += 1;
    },
  });
  await controller.notifyPending();
  assert.equal(claimCalls, 1);
  assert.equal(permissionChecks, 1);
  assert.equal(toasts, 0, "权限不可用时不能用 Toast 兜底");
  assert.equal(systems, 0);
  await controller.notifyPending();
  assert.equal(systems, 0, "同一事件不重复尝试系统通知");
  controller.dispose();
});

test("proxy coordinator serializes duplicate triggers and never delivers the same incident twice", async () => {
  const gate = deferred();
  let claimCalls = 0;
  const toasts = [];
  const controller = createProxyNoticeCoordinator({
    claim: async () => {
      claimCalls += 1;
      if (claimCalls === 1) return gate.promise;
      return notice();
    },
    getPreferences: () => ({ notifyEnabled: true, notifyError: true, notifyAuth: true }),
    isBackground: () => false,
    getSystemNotifier: async () => null,
    deliverToast: (item) => toasts.push(item),
    deliverSystem: () => undefined,
  });

  const first = controller.notifyPending();
  const second = controller.notifyPending();
  const third = controller.notifyPending();
  gate.resolve(notice());
  await Promise.all([first, second, third]);
  assert.ok(claimCalls >= 1);
  assert.equal(toasts.length, 1, "重复提示只交付一次");
  assert.equal(toasts[0].incidentId, "inc-1");

  // 即使后端异常地再次返回同一事件 ID，也不再交付。
  await controller.notifyPending();
  assert.equal(toasts.length, 1);
  controller.dispose();
});

test("proxy coordinator handles claim failure, disposal during claim, and non-proxy payloads", async () => {
  const errors = [];
  let claimCalls = 0;
  let toasts = 0;
  const controller = createProxyNoticeCoordinator({
    claim: async () => {
      claimCalls += 1;
      if (claimCalls === 1) throw new Error("ipc down");
      if (claimCalls === 2) return notice({ kind: "disk_full" });
      return notice();
    },
    getPreferences: () => ({ notifyEnabled: true, notifyError: true, notifyAuth: true }),
    isBackground: () => false,
    getSystemNotifier: async () => null,
    deliverToast: () => {
      toasts += 1;
    },
    deliverSystem: () => undefined,
    onError: (stage, err) => errors.push([stage, err.message]),
  });
  await controller.notifyPending();
  assert.deepEqual(errors, [["claim", "ipc down"]]);
  assert.equal(toasts, 0);
  await controller.notifyPending();
  assert.equal(toasts, 0, "非代理摘要不交付");
  await controller.notifyPending();
  assert.equal(toasts, 1);
  controller.dispose();

  const gate = deferred();
  let disposedToasts = 0;
  const slow = createProxyNoticeCoordinator({
    claim: () => gate.promise,
    getPreferences: () => ({ notifyEnabled: true, notifyError: true, notifyAuth: true }),
    isBackground: () => false,
    getSystemNotifier: async () => null,
    deliverToast: () => {
      disposedToasts += 1;
    },
    deliverSystem: () => undefined,
  });
  const pending = slow.notifyPending();
  slow.dispose();
  gate.resolve(notice());
  await pending;
  assert.equal(disposedToasts, 0, "销毁后迟到领取不能弹出");
});

test("App.tsx wires proxy claim, preference gating, single channel and proxy settings entry", () => {
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  assert.match(app, /invoke<AppNotice \| null>\("proxy_claim_notice"\)/);
  assert.match(app, /connectNoticeBridge<AppNotice>/);
  assert.match(app, /resolveNoticePreferences\(notifyRef\.current\)/);
  assert.match(app, /createProxyNoticeCoordinator<AppNotice>/);
  assert.match(app, /isProxyNoticeKind\(notice\.kind\)/);
  assert.ok(app.indexOf("isProxyNoticeKind(notice.kind)") < app.indexOf("if (notice.suppress) return;"));
  assert.match(app, /isProxyDerivedNotice\(notice\)/);
  assert.match(app, /getPreferences: \(\) => \(proxyPrefsReadyRef\.current \? notifyRef\.current : null\)/);
  assert.match(app, /isAppInBackground\(document\.visibilityState\)/);
  assert.match(app, /getSystemNotifier: \(\) => bridge\.systemReady/);
  assert.match(app, /bridge\.ready\.then/);
  assert.match(app, /window\.addEventListener\(OPEN_PROXY_EVENT/);
  assert.match(app, /window\.dispatchEvent\(new CustomEvent\(OPEN_PROXY_EVENT\)\)/);
  assert.match(app, /sessionStorage\.setItem\(PROXY_SETTINGS_ENTRY_KEY, PROXY_SETTINGS_PAGE\)/);
  assert.match(app, /localStorage\.setItem\(PROXY_SETTINGS_ENTRY_KEY, PROXY_SETTINGS_PAGE\)/);
  assert.match(app, /setSettingsPage\(PROXY_SETTINGS_PAGE_KEY\)/);
  assert.match(app, /if \(isProxyError\(err\)\) return;/);
  assert.equal(OPEN_PROXY_EVENT, "omnirec:open-proxy");
  assert.equal(PROXY_SETTINGS_ENTRY_KEY, "omnirec.settings.openPage");
  assert.equal(PROXY_SETTINGS_PAGE, "proxy");

  // 后端事件自身只作为领取提示，不得直接把 payload 交给格式化/Toast。
  const proxyBranch = app.slice(
    app.indexOf("if (isProxyNoticeKind(notice.kind))"),
    app.indexOf("if (isProxyDerivedNotice(notice))"),
  );
  assert.ok(!proxyBranch.includes("formatAppNotice"), "代理事件提示不能直接格式化展示");
  assert.ok(!proxyBranch.includes("notify.toast"), "代理事件提示不能直接弹出 Toast");
  assert.ok(proxyBranch.includes("notifyPending"), "代理事件应触发与后端原子领取");
});

test("Rust notice module keeps clock-testable fixed windows and required hooks", () => {
  const source = readFileSync(new URL("../src-tauri/src/proxy/notice.rs", import.meta.url), "utf8");
  assert.match(source, /const AGGREGATE_MS: i64 = 3_000;/);
  assert.match(source, /const STABLE_MS: i64 = 60_000;/);
  for (const symbol of [
    "pub fn init(app: AppHandle, db: Arc<Db>)",
    "pub fn configure(config: &ProxyConfig)",
    "pub fn blocked(platform: &str, purpose: Purpose)",
    "pub fn resolved(platform: &str, purpose: Purpose)",
    "pub fn waiting(platform: &str, room_id: &str, session_id: &str, enabled: bool)",
    "pub fn remove_room(room_id: &str)",
    "pub fn claim() -> Option<AppNotice>",
    "pub async fn with_rooms<F: std::future::Future>(rooms: Vec<String>, f: F) -> F::Output",
  ]) {
    assert.ok(source.includes(symbol), `notice.rs missing ${symbol}`);
  }
  assert.match(source, /fn summary_is_due_after_three_seconds_without_five_minute_wait/);
  assert.match(source, /fn silent_rooms_are_excluded_and_do_not_consume_notice/);
  assert.match(source, /fn recovery_jitter_within_stable_window_reuses_incident_without_new_notice/);
  assert.match(source, /fn member_changes_prune_only_matching_entries/);
  assert.match(source, /fn concurrent_claim_returns_summary_exactly_once_and_recomputes_waiting/);
});
