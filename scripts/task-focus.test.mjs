import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { layerHandlesKey } from "../src/lib/keyboard.ts";
import { activateFocusTrap } from "../src/lib/focusTrap.ts";
import { platformReturnFocusRow } from "../src/features/tasks/taskListLogic.ts";
import {
  createTaskDrawerFocusOrigin,
  createTaskFocusController,
  createTaskListFocusOrigin,
  findTaskFocusReturnTarget,
  findTaskRunRow,
  hasBlockingTopLayer,
  isUsableFocusTarget,
  shouldRestoreFocusAfterClose,
} from "../src/features/tasks/taskFocus.ts";
import { createDialogFocusRestore } from "../src/components/arc/dialog/dialogFocus.ts";
import { resolveRowActionTrigger } from "../src/features/tasks/taskRowAction.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");

function matchesSegment(element, segment) {
  if (segment.startsWith("[")) {
    const match = segment.match(/^\[([a-zA-Z0-9_-]+)(?:=['"]?([^'"\]]*)['"]?)?\]$/);
    if (!match) return false;
    const [, name, expected] = match;
    const actual = element.getAttribute(name);
    if (expected === undefined) return actual != null;
    return actual === expected;
  }
  if (segment.startsWith(".")) return (element.classes ?? []).includes(segment.slice(1));
  if (segment.startsWith("#")) return element.id === segment.slice(1);
  return String(element.tagName ?? "").toLowerCase() === segment.toLowerCase();
}

function matchesSelector(element, selector) {
  return selector.split(",").some((alternative) => {
    const segments =
      alternative
        .trim()
        .match(/\[[^\]]+\]|\.[A-Za-z0-9_-]+|#[A-Za-z0-9_-]+|[A-Za-z][A-Za-z0-9_-]*/g) ?? [];
    return segments.length > 0 && segments.every((segment) => matchesSegment(element, segment));
  });
}

function makeElement(doc, options = {}) {
  const attrs = new Map(Object.entries(options.attrs ?? {}));
  if (options.id) attrs.set("id", options.id);
  if (options.hidden) attrs.set("hidden", "");
  if (options.disabled) attrs.set("disabled", "");
  const element = {
    tagName: options.tagName ?? "DIV",
    id: options.id ?? "",
    tabIndex: options.tabIndex ?? 0,
    disabled: options.disabled ?? false,
    hidden: options.hidden ?? false,
    isConnected: options.connected ?? true,
    dataset: { ...(options.dataset ?? {}) },
    parentElement: options.parent ?? null,
    children: [],
    classes: options.classes ?? [],
    rects: options.rects ?? 1,
    computedStyle: options.computedStyle ?? {},
    focusCalls: [],
    getAttribute(name) {
      return attrs.has(name) ? attrs.get(name) : null;
    },
    hasAttribute(name) {
      return attrs.has(name);
    },
    setAttribute(name, value) {
      attrs.set(name, String(value));
    },
    removeAttribute(name) {
      attrs.delete(name);
    },
    contains(node) {
      return Boolean(node) && isDescendant(node, this);
    },
    closest(selector) {
      let node = this;
      while (node) {
        if (matchesSelector(node, selector)) return node;
        node = node.parentElement ?? null;
      }
      return null;
    },
    getClientRects() {
      return this.rects > 0 ? [{ width: 1, height: 1 }] : [];
    },
    focus(options) {
      this.focusCalls.push(options ?? null);
      if (this.disabled || !this.isConnected || this.hidden || this.rects === 0) return;
      doc.activeElement = this;
    },
  };
  return element;
}

function isDescendant(node, ancestor) {
  let current = node;
  while (current) {
    if (current === ancestor) return true;
    current = current.parentElement ?? null;
  }
  return false;
}

function detach(doc, element) {
  const stack = [element];
  while (stack.length > 0) {
    const node = stack.pop();
    node.isConnected = false;
    const index = doc.elements.indexOf(node);
    if (index >= 0) doc.elements.splice(index, 1);
    stack.push(...node.children);
  }
  if (doc.activeElement && isDescendant(doc.activeElement, element)) {
    doc.activeElement = doc.body;
  }
  if (element.parentElement) {
    element.parentElement.children = element.parentElement.children.filter(
      (child) => child !== element,
    );
    element.parentElement = null;
  }
}

function createFakeDocument() {
  const doc = {
    elements: [],
    activeElement: null,
    body: null,
    documentElement: null,
    defaultView: null,
    create(options) {
      return makeElement(doc, options);
    },
    add(optionsOrElement = {}) {
      const element =
        optionsOrElement && typeof optionsOrElement.getAttribute === "function"
          ? optionsOrElement
          : makeElement(doc, optionsOrElement);
      if (!element.parentElement) element.parentElement = doc.body;
      if (element.parentElement === doc.body) doc.body.children.push(element);
      doc.elements.push(element);
      return element;
    },
    addChild(parent, options = {}) {
      const element = makeElement(doc, { ...options, parent });
      parent.children.push(element);
      doc.elements.push(element);
      return element;
    },
    remove(element) {
      detach(doc, element);
    },
    querySelectorAll(selector) {
      return doc.elements.filter(
        (element) => element.isConnected && matchesSelector(element, selector),
      );
    },
    querySelector(selector) {
      return doc.querySelectorAll(selector)[0] ?? null;
    },
    getElementById(id) {
      return (
        doc.elements.find((element) => element.id === id && element.isConnected) ?? null
      );
    },
  };
  doc.body = makeElement(doc, { tagName: "BODY", tabIndex: -1 });
  doc.documentElement = makeElement(doc, { tagName: "HTML", tabIndex: -1 });
  doc.body.parentElement = doc.documentElement;
  doc.activeElement = doc.body;
  return doc;
}

function createFrameWindow({ withObserver = false } = {}) {
  let nextId = 1;
  let nextTimerId = 1;
  const frames = new Map();
  const timers = new Map();
  const win = {
    requestAnimationFrame(callback) {
      const id = nextId;
      nextId += 1;
      frames.set(id, callback);
      return id;
    },
    cancelAnimationFrame(id) {
      frames.delete(id);
    },
    setTimeout(callback, delay = 0) {
      win.lastDelay = delay;
      const id = nextTimerId;
      nextTimerId += 1;
      timers.set(id, callback);
      return id;
    },
    clearTimeout(id) {
      timers.delete(id);
    },
    pendingFrames() {
      return frames.size;
    },
    pendingTimers() {
      return timers.size;
    },
    runFrame() {
      const entries = [...frames.entries()];
      frames.clear();
      for (const [, callback] of entries) callback(0);
      return entries.length;
    },
    runFrames(count = 1) {
      let total = 0;
      for (let index = 0; index < count; index += 1) total += win.runFrame();
      return total;
    },
    runTimer() {
      const entries = [...timers.entries()];
      timers.clear();
      for (const [, callback] of entries) callback();
      return entries.length;
    },
    runTimers(count = 1) {
      let total = 0;
      for (let index = 0; index < count; index += 1) total += win.runTimer();
      return total;
    },
  };
  if (withObserver) {
    const observers = [];
    class FakeMutationObserver {
      constructor(callback) {
        this.callback = callback;
        this.disconnected = false;
        this.target = null;
        observers.push(this);
      }
      observe(target, options) {
        this.target = target;
        this.options = options;
        this.disconnected = false;
      }
      disconnect() {
        this.disconnected = true;
      }
    }
    win.MutationObserver = FakeMutationObserver;
    win.observerCount = () => observers.filter((observer) => !observer.disconnected).length;
    win.notifyMutation = () => {
      for (const observer of [...observers]) {
        if (!observer.disconnected) observer.callback([], observer);
      }
    };
  }
  return win;
}

function addRow(doc, runId, options = {}) {
  return doc.add({
    attrs: { "data-run-id": runId, ...(options.attrs ?? {}) },
    dataset: { runId, ...(options.dataset ?? {}) },
    ...options,
  });
}

function addPlatformRow(doc, platform, options = {}) {
  return doc.add({
    attrs: { "data-platform-row": platform, ...(options.attrs ?? {}) },
    dataset: { platformRow: platform, ...(options.dataset ?? {}) },
    ...options,
  });
}

function addTab(doc, tab, options = {}) {
  return doc.add({
    tagName: "BUTTON",
    id: `tasks-tab-${tab}`,
    attrs: { role: "tab", ...(options.attrs ?? {}) },
    ...options,
  });
}

function addSearchTrigger(doc, options = {}) {
  return doc.add({ tagName: "BUTTON", ...options });
}

function makeOrigin(entry, runId, source = null, extra = {}) {
  return {
    entry,
    platform: extra.platform ?? null,
    initialRunId: extra.initialRunId ?? runId,
    runId: extra.runId ?? runId,
    incidentId: extra.incidentId ?? null,
    source,
  };
}

function setupController(options = {}) {
  const doc = createFakeDocument();
  const win = createFrameWindow(options);
  const controller = createTaskFocusController({
    window: win,
    document: doc,
    isAlive: options.isAlive,
  });
  return { doc, win, controller };
}

function setupFocusPair(options = {}) {
  const doc = createFakeDocument();
  const win = createFrameWindow(options);
  const taskController = createTaskFocusController({ window: win, document: doc });
  const dialog = createDialogFocusRestore({ window: win, document: doc });
  return { doc, win, taskController, dialog };
}

function runScheduledStep(win, order) {
  if (order === "timer-first") {
    win.runTimer();
    win.runFrame();
  } else {
    win.runFrame();
    win.runTimer();
  }
}

test("top-level alertdialog takes keyboard priority over the task detail drawer", (t) => {
  const selectors = [];
  const drawer = { role: "dialog", contains: (node) => node === drawer };
  const alert = { role: "alertdialog", contains: (node) => node === alert };
  let layers = [drawer];
  const original = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "document", {
    configurable: true,
    value: {
      querySelectorAll(selector) {
        selectors.push(selector);
        return layers.filter((layer) => selector.includes(`[role="${layer.role}"]`));
      },
    },
  });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, "document", original);
    else delete globalThis.document;
  });

  assert.equal(layerHandlesKey({ defaultPrevented: false }, drawer), false);
  layers = [drawer, alert];
  // 确认框是独立顶层 alertdialog：底层抽屉的 Tab/Escape 都必须让位。
  assert.equal(layerHandlesKey({ defaultPrevented: false }, drawer), true);
  assert.ok(
    selectors.every((selector) => selector.includes('[role="alertdialog"]')),
    "layer lookup must include alertdialog",
  );
  // Radix 已消费 Escape（defaultPrevented）时抽屉也不再重复处理。
  assert.equal(layerHandlesKey({ defaultPrevented: true }, drawer), true);
  layers = [drawer];
  assert.equal(layerHandlesKey({ defaultPrevented: false }, drawer), false);
});

test("drawer focus trap yields Tab/Shift+Tab to confirm alertdialog and Escape only closes the alertdialog first", (t) => {
  let active = null;
  let focused = null;
  const makeFocusable = (id) => ({
    id,
    tabIndex: 0,
    focus() {
      focused = this;
      active = this;
    },
    getAttribute: () => null,
    closest: () => null,
    getClientRects: () => ({ length: 1 }),
  });
  const cancel = makeFocusable("cancel");
  const retry = makeFocusable("retry");
  const drawerFocusables = [cancel, retry];
  const drawer = {
    role: "dialog",
    focus() {
      active = drawer;
    },
    contains(node) {
      return node === drawer || drawerFocusables.includes(node);
    },
    querySelectorAll: () => drawerFocusables,
  };
  const alertButton = makeFocusable("alert-confirm");
  const alert = {
    role: "alertdialog",
    contains(node) {
      return node === alert || node === alertButton;
    },
  };
  let layers = [drawer, alert];
  let missingAlertSelector = false;
  const doc = {
    get activeElement() {
      return active;
    },
    querySelectorAll(selector) {
      if (!selector.includes('[role="alertdialog"]')) missingAlertSelector = true;
      return layers.filter((layer) => selector.includes(`[role="${layer.role}"]`));
    },
    getElementById: () => null,
  };
  const listeners = new Map();
  const win = {
    addEventListener(type, fn) {
      listeners.set(type, fn);
    },
    removeEventListener(type) {
      listeners.delete(type);
    },
  };
  const oldWin = Object.getOwnPropertyDescriptor(globalThis, "window");
  const oldDoc = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "window", { configurable: true, value: win });
  Object.defineProperty(globalThis, "document", { configurable: true, value: doc });
  t.after(() => {
    if (oldWin) Object.defineProperty(globalThis, "window", oldWin);
    else delete globalThis.window;
    if (oldDoc) Object.defineProperty(globalThis, "document", oldDoc);
    else delete globalThis.document;
  });

  const release = activateFocusTrap(drawer, null);
  active = alertButton;
  const keydown = (key, shiftKey = false) => {
    let prevented = false;
    listeners.get("keydown")({
      key,
      shiftKey,
      defaultPrevented: false,
      preventDefault() {
        prevented = true;
      },
    });
    return prevented;
  };

  // 确认框打开时，抽屉捕获阶段不能抢走 Tab/Shift+Tab，也不能把焦点拉回底层抽屉。
  focused = null;
  assert.equal(keydown("Tab"), false);
  assert.equal(focused, null);
  assert.equal(active, alertButton);
  assert.equal(keydown("Tab", true), false);
  assert.equal(focused, null);
  assert.equal(active, alertButton);

  // 确认框关闭后，抽屉恢复正常焦点循环。
  layers = [drawer];
  active = retry;
  assert.equal(keydown("Tab"), true);
  assert.equal(focused, cancel);
  assert.equal(keydown("Tab", true), true);
  assert.equal(focused, retry);
  assert.equal(missingAlertSelector, false);

  // Escape：确认框打开时只关闭确认框，底层抽屉保持不动；关闭后才轮到抽屉关闭。
  let drawerClosed = false;
  const drawerKeydown = (event) => {
    if (layerHandlesKey(event, drawer)) return;
    if (event.key === "Escape") {
      event.preventDefault();
      drawerClosed = true;
    }
  };
  const escape = (defaultPrevented = false) => {
    let prevented = false;
    drawerKeydown({
      key: "Escape",
      defaultPrevented,
      preventDefault() {
        prevented = true;
      },
    });
    return prevented;
  };
  layers = [drawer, alert];
  assert.equal(escape(false), false);
  assert.equal(escape(true), false);
  assert.equal(drawerClosed, false);
  layers = [drawer];
  assert.equal(escape(false), true);
  assert.equal(drawerClosed, true);

  release();
  assert.equal(listeners.size, 0);

  const keyboard = read("../src/lib/keyboard.ts");
  const drawerSource = read("../src/features/tasks/TaskDetailDrawer.tsx");
  const actionsSource = read("../src/features/tasks/TaskActions.tsx");
  assert.match(keyboard, /\[role="alertdialog"\]/);
  assert.match(actionsSource, /role="alertdialog"/);
  assert.match(drawerSource, /activateFocusTrap\(panel\)/);
  const escapeStart = drawerSource.indexOf("const handler = (event: KeyboardEvent) => {");
  const escapeEnd = drawerSource.indexOf('window.addEventListener("keydown", handler)', escapeStart);
  assert.ok(escapeStart > 0 && escapeEnd > escapeStart);
  const escapeHandler = drawerSource.slice(escapeStart, escapeEnd);
  assert.ok(
    escapeHandler.indexOf("layerHandlesKey(event, panelRef.current)") <
      escapeHandler.indexOf("onClose()"),
    "drawer Escape handler checks higher layers before closing",
  );
});

test("usable focus target rejects body, disconnected, hidden, disabled and non-focusable controls", () => {
  const doc = createFakeDocument();
  doc.defaultView = {
    getComputedStyle(element) {
      return element.computedStyle;
    },
  };
  const row = addRow(doc, "session:a");
  assert.equal(isUsableFocusTarget(row, doc), true);
  assert.equal(isUsableFocusTarget(doc.body, doc), false);
  assert.equal(isUsableFocusTarget(doc.documentElement, doc), false);
  assert.equal(isUsableFocusTarget(null, doc), false);

  const disconnected = doc.create({ connected: false });
  const hiddenFlag = doc.create({ hidden: true });
  const hiddenAttr = doc.create({ attrs: { hidden: "" } });
  const ariaHidden = doc.create({ attrs: { "aria-hidden": "true" } });
  const disabledFlag = doc.create({ disabled: true });
  const disabledAttr = doc.create({ attrs: { disabled: "" } });
  const ariaDisabled = doc.create({ attrs: { "aria-disabled": "true" } });
  const negativeTab = doc.create({ tabIndex: -1 });
  const zeroRects = doc.create({ rects: 0 });
  const computedHidden = doc.create({ computedStyle: { display: "none" } });
  const inertParent = doc.add({ attrs: { inert: "" } });
  const inertChild = doc.addChild(inertParent, { tagName: "BUTTON" });
  for (const candidate of [
    disconnected,
    hiddenFlag,
    hiddenAttr,
    ariaHidden,
    disabledFlag,
    disabledAttr,
    ariaDisabled,
    negativeTab,
    zeroRects,
    computedHidden,
    inertChild,
  ]) {
    assert.equal(isUsableFocusTarget(candidate, doc), false);
  }

  doc.activeElement = row;
  assert.equal(createTaskListFocusOrigin("session:a", undefined, doc).source, row);
  doc.activeElement = doc.body;
  assert.equal(createTaskListFocusOrigin("session:a", undefined, doc).source, null);
});

test("list focus origin uses explicit trigger and verifies run plus pending incident identity", () => {
  const doc = createFakeDocument();
  const tab = addTab(doc, "running");
  const rowA = addRow(doc, "session:a");
  const buttonA = doc.addChild(rowA, { tagName: "BUTTON" });
  const rowB = addRow(doc, "session:b");
  const buttonB = doc.addChild(rowB, { tagName: "BUTTON" });
  const outsideInput = doc.add({ tagName: "INPUT" });
  const context = { tab: "running", searchTrigger: null };

  doc.activeElement = rowA;
  assert.equal(createTaskListFocusOrigin("session:a", undefined, doc).source, rowA);
  doc.activeElement = buttonA;
  assert.equal(createTaskListFocusOrigin("session:a", undefined, doc).source, buttonA);
  // 搜索框、其他行或浏览器残留的上一控件焦点不能冒充当前打开行的来源。
  assert.equal(
    createTaskListFocusOrigin("session:a", { trigger: outsideInput }, doc).source,
    null,
  );
  assert.equal(
    createTaskListFocusOrigin("session:a", { trigger: rowB }, doc).source,
    null,
  );
  assert.equal(
    createTaskListFocusOrigin("session:a", { trigger: buttonB }, doc).source,
    null,
  );
  assert.equal(
    createTaskListFocusOrigin("session:b", { trigger: buttonA }, doc).source,
    null,
  );
  doc.remove(buttonA);
  assert.equal(
    createTaskListFocusOrigin("session:a", { trigger: buttonA }, doc).source,
    null,
  );
  doc.remove(rowA);
  assert.equal(createTaskListFocusOrigin("session:a", undefined, doc).source, null);

  // 错误归属的来源在归还时退到实际目标行，而不是回到无关控件。
  const rowC = addRow(doc, "session:c");
  const rowD = addRow(doc, "session:d");
  const unrelated = doc.addChild(rowD, { tagName: "BUTTON" });
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("list", "session:c", unrelated), doc, context),
    rowC,
  );
  doc.remove(rowC);
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("list", "session:c", unrelated), doc, context),
    tab,
  );
  assert.equal(unrelated.focusCalls.length, 0);

  // 行节点被复用改挂到别的 run id 时，旧来源不能再被认作当前行控件。
  const rowE = addRow(doc, "session:e");
  const reusedSource = doc.addChild(rowE, { tagName: "BUTTON" });
  const originE = createTaskListFocusOrigin("session:e", { trigger: reusedSource }, doc);
  assert.equal(findTaskFocusReturnTarget(originE, doc, context), reusedSource);
  rowE.setAttribute("data-run-id", "session:other");
  rowE.dataset.runId = "session:other";
  assert.equal(
    createTaskListFocusOrigin("session:e", { trigger: reusedSource }, doc).source,
    null,
  );
  assert.equal(findTaskFocusReturnTarget(originE, doc, context), tab);
  assert.equal(reusedSource.focusCalls.length, 0);

  // 过渡重建时同样核验来源行身份：不相关的旧节点被改为别的行后不能作为回落目标。
  const oldRow = addRow(doc, "starting:r1");
  const wrongSource = doc.addChild(oldRow, { tagName: "BUTTON" });
  const transitioned = makeOrigin("list", "starting:r1", wrongSource, {
    runId: "session:new",
  });
  oldRow.setAttribute("data-run-id", "session:other");
  oldRow.dataset.runId = "session:other";
  assert.equal(findTaskFocusReturnTarget(transitioned, doc, context), tab);
  assert.equal(wrongSource.focusCalls.length, 0);

  // 同一 run 的两条待处理事项不可互换：显式触发器优先，错误 activeElement/错事项行不得冒充。
  const pendingTab = addTab(doc, "pending");
  const pendingContext = { tab: "pending", searchTrigger: null };
  const pendingRunId = "lab-recheck-split-1-c0";
  const rowPost = doc.add({
    attrs: { "data-run-id": pendingRunId, "data-incident-id": "incident-post" },
    dataset: { runId: pendingRunId },
  });
  const detailPost = doc.addChild(rowPost, { tagName: "BUTTON" });
  const rowRecord = doc.add({
    attrs: { "data-run-id": pendingRunId, "data-incident-id": "incident-record" },
    dataset: { runId: pendingRunId },
  });
  const detailRecord = doc.addChild(rowRecord, { tagName: "BUTTON" });
  assert.equal(findTaskRunRow(doc, pendingRunId), rowPost);
  assert.equal(findTaskRunRow(doc, pendingRunId, "incident-record"), rowRecord);
  assert.equal(findTaskRunRow(doc, pendingRunId, "incident-post"), rowPost);
  assert.equal(findTaskRunRow(doc, pendingRunId, "incident-missing"), null);

  // WebKit 点击第二条详情时 activeElement 可能仍停在第一条详情；显式触发器和事项身份必须胜出。
  doc.activeElement = detailPost;
  const recordOrigin = createTaskListFocusOrigin(
    pendingRunId,
    { trigger: detailRecord, incidentId: "incident-record" },
    doc,
  );
  assert.equal(recordOrigin.source, detailRecord);
  assert.equal(recordOrigin.incidentId, "incident-record");
  assert.equal(findTaskFocusReturnTarget(recordOrigin, doc, pendingContext), detailRecord);

  // 显式触发器丢失（null）时不回退到旧 activeElement，而是回到同一事项的重建行。
  const noTriggerOrigin = createTaskListFocusOrigin(
    pendingRunId,
    { trigger: null, incidentId: "incident-record" },
    doc,
  );
  assert.equal(noTriggerOrigin.source, null);
  assert.equal(findTaskFocusReturnTarget(noTriggerOrigin, doc, pendingContext), rowRecord);

  // activeElement 回退也必须按事项身份核验：停在第一条时不能作为第二条的来源。
  const fallbackSourceOrigin = createTaskListFocusOrigin(
    pendingRunId,
    { incidentId: "incident-record" },
    doc,
  );
  assert.equal(fallbackSourceOrigin.source, null);
  assert.equal(findTaskFocusReturnTarget(fallbackSourceOrigin, doc, pendingContext), rowRecord);

  // 来源触发器重建/断开后回到对应事项行；第二事项整行消失时回当前页签，绝不落到第一事项。
  doc.remove(detailRecord);
  assert.equal(findTaskFocusReturnTarget(recordOrigin, doc, pendingContext), rowRecord);
  doc.remove(rowRecord);
  assert.equal(findTaskFocusReturnTarget(recordOrigin, doc, pendingContext), pendingTab);
  assert.equal(detailPost.focusCalls.length, 0);

  // 同一事项重建的新行可被找回；事项身份变化或换成另一事项时不得误认。
  const rebuiltColumn = doc.add({
    attrs: { "data-run-id": pendingRunId, "data-incident-id": "incident-record" },
    dataset: { runId: pendingRunId },
  });
  const rebuiltDetail = doc.addChild(rebuiltColumn, { tagName: "BUTTON" });
  assert.equal(findTaskFocusReturnTarget(recordOrigin, doc, pendingContext), rebuiltColumn);
  rebuiltColumn.setAttribute("data-incident-id", "incident-other");
  assert.equal(findTaskFocusReturnTarget(recordOrigin, doc, pendingContext), pendingTab);
  assert.equal(
    createTaskListFocusOrigin(
      pendingRunId,
      { trigger: rebuiltDetail, incidentId: "incident-record" },
      doc,
    ).source,
    null,
  );
  assert.equal(detailPost.focusCalls.length, 0);

  // 平台与搜索定位入口继续忽略无关来源，分别回到平台行与当前对应行。
  const platformRow = addPlatformRow(doc, "bilibili");
  assert.equal(
    findTaskFocusReturnTarget(
      makeOrigin("platform", "session:p", unrelated, { platform: "bilibili" }),
      doc,
      context,
    ),
    platformRow,
  );
  const searchRow = addRow(doc, "session:search");
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("search", "session:search", unrelated), doc, context),
    searchRow,
  );
});

test("focus return resolution prefers the matching row, post-transition row, then safe fallbacks", () => {
  const doc = createFakeDocument();
  const runningTab = addTab(doc, "running");
  const historyTab = addTab(doc, "history");
  const searchTrigger = addSearchTrigger(doc);
  const rowA = addRow(doc, "session:a");
  const sourceButton = doc.addChild(rowA, { tagName: "BUTTON" });
  const context = { tab: "running", searchTrigger };

  assert.equal(findTaskRunRow(doc, "session:a"), rowA);
  assert.equal(findTaskRunRow(doc, "missing"), null);
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("list", "session:a", sourceButton), doc, context),
    sourceButton,
  );

  // 原触发控件断开（虚拟化/重渲染）时回到同 run id 的新行。
  doc.remove(sourceButton);
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("list", "session:a", sourceButton), doc, context),
    rowA,
  );

  // 行被筛选/移除时退到当前页签。
  doc.remove(rowA);
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("list", "session:a", sourceButton), doc, context),
    runningTab,
  );
  doc.activeElement = historyTab;
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("list", "session:a", sourceButton), doc, {
      tab: "history",
      searchTrigger,
    }),
    historyTab,
  );

  // 开录占位/合并任务过渡后优先新行，即使旧来源仍连接。
  const oldSource = addRow(doc, "starting:room-1");
  const newRow = addRow(doc, "session:new-1");
  assert.equal(
    findTaskFocusReturnTarget(
      makeOrigin("list", "starting:room-1", oldSource, { runId: "session:new-1" }),
      doc,
      context,
    ),
    newRow,
  );
  doc.remove(newRow);
  assert.equal(
    findTaskFocusReturnTarget(
      makeOrigin("list", "starting:room-1", oldSource, { runId: "session:new-1" }),
      doc,
      context,
    ),
    oldSource,
  );
  doc.remove(oldSource);
  const taskRow = addRow(doc, "task:m1");
  const mergeOutput = addRow(doc, "session:m1");
  assert.equal(
    findTaskFocusReturnTarget(
      makeOrigin("list", "task:m1", taskRow, { runId: "session:m1" }),
      doc,
      context,
    ),
    mergeOutput,
  );
  doc.remove(mergeOutput);
  doc.remove(taskRow);

  // 搜索定位入口：对应行优先，否则回退当前页签/事件检索触发按钮，绝不返回已关闭弹窗内控件。
  const searchRow = addRow(doc, "session:search");
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("search", "session:search"), doc, {
      tab: "history",
      searchTrigger,
    }),
    searchRow,
  );
  doc.remove(searchRow);
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("search", "session:search"), doc, {
      tab: "history",
      searchTrigger,
    }),
    historyTab,
  );
  doc.remove(historyTab);
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("search", "session:search"), doc, {
      tab: "history",
      searchTrigger,
    }),
    searchTrigger,
  );
  searchTrigger.disabled = true;
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("search", "session:search"), doc, {
      tab: "history",
      searchTrigger,
    }),
    null,
  );
  searchTrigger.disabled = false;

  // 平台入口保留“对应平台行 -> 首个可用行”的既有回落；无行时再退到页签/检索入口。
  const douyu = addPlatformRow(doc, "douyu");
  const bilibili = addPlatformRow(doc, "bilibili");
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("platform", "session:p", null, { platform: "bilibili" }), doc, context),
    bilibili,
  );
  bilibili.hidden = true;
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("platform", "session:p", null, { platform: "bilibili" }), doc, context),
    douyu,
  );
  doc.remove(douyu);
  assert.equal(
    findTaskFocusReturnTarget(makeOrigin("platform", "session:p", null, { platform: "bilibili" }), doc, context),
    runningTab,
  );
});

test("frame scheduler restores focus once, cancels stale frames and respects new focus or disposal", () => {
  const { doc, win, controller } = setupController();
  const row = addRow(doc, "session:a");
  const tab = addTab(doc, "running");
  const source = doc.addChild(row, { tagName: "BUTTON" });
  const context = { tab: "running", searchTrigger: tab };

  controller.begin(makeOrigin("list", "session:a", source));
  assert.equal(win.pendingFrames(), 0);
  controller.close(true, context);
  assert.equal(win.pendingFrames(), 1);
  win.runFrame();
  assert.equal(source.focusCalls.length, 1);
  assert.deepEqual(source.focusCalls[0], { preventScroll: true });
  assert.equal(doc.activeElement, source);
  assert.equal(win.pendingFrames(), 0);
  win.runFrame();
  assert.equal(source.focusCalls.length, 1, "restoration runs only once");

  // 取消旧帧后不再归还。
  controller.begin(makeOrigin("list", "session:a", source));
  controller.close(true, context);
  controller.cancelReturn();
  assert.equal(win.pendingFrames(), 0);
  win.runFrame();
  assert.equal(source.focusCalls.length, 1);

  // 同帧快速切换入口：旧入口的帧被取消，只归还新入口来源。
  const rowB = addRow(doc, "session:b");
  const sourceB = doc.addChild(rowB, { tagName: "BUTTON" });
  controller.begin(makeOrigin("list", "session:a", source));
  controller.close(true, context);
  controller.begin(makeOrigin("list", "session:b", sourceB));
  assert.equal(win.pendingFrames(), 0);
  controller.close(true, context);
  assert.equal(win.pendingFrames(), 1);
  doc.activeElement = doc.body;
  win.runFrame();
  assert.equal(source.focusCalls.length, 1);
  assert.equal(sourceB.focusCalls.length, 1);
  assert.equal(doc.activeElement, sourceB);

  // 新焦点已建立时绝不抢回旧来源。
  controller.begin(makeOrigin("list", "session:a", source));
  controller.close(true, context);
  const newInput = doc.add({ tagName: "INPUT" });
  doc.activeElement = newInput;
  win.runFrame();
  assert.equal(source.focusCalls.length, 1);
  assert.equal(doc.activeElement, newInput);
  assert.equal(win.pendingFrames(), 0);

  // 用户主动筛选/关闭不归还，且清除来源。
  controller.begin(makeOrigin("list", "session:a", source));
  controller.close(false, context);
  assert.equal(win.pendingFrames(), 0);
  win.runFrame();
  assert.equal(source.focusCalls.length, 1);

  // 卸载或组件失活：取消 rAF 且不触碰新的焦点。
  controller.begin(makeOrigin("list", "session:a", source));
  controller.close(true, context);
  controller.dispose();
  assert.equal(win.pendingFrames(), 0);
  doc.activeElement = doc.body;
  win.runFrame();
  assert.equal(source.focusCalls.length, 1);

  let alive = true;
  const { doc: doc2, win: win2, controller: controller2 } = setupController({
    isAlive: () => alive,
  });
  const row2 = addRow(doc2, "session:a");
  controller2.begin(makeOrigin("list", "session:a", row2));
  controller2.close(true, { tab: "running" });
  alive = false;
  win2.runFrame();
  assert.equal(row2.focusCalls.length, 0);
  assert.equal(win2.pendingFrames(), 0);
});

test("confirm alertdialog defers return without stealing focus and restores after close by user intent", () => {
  const { doc, win, controller } = setupController({ withObserver: true });
  const row = addRow(doc, "session:a");
  const source = doc.addChild(row, { tagName: "BUTTON" });
  const tab = addTab(doc, "running");
  const context = { tab: "running", searchTrigger: tab };
  const alert = doc.add({ attrs: { role: "alertdialog", "aria-modal": "true" } });
  const alertButton = doc.addChild(alert, { tagName: "BUTTON" });
  doc.activeElement = alertButton;

  controller.begin(makeOrigin("list", "session:a", source));
  controller.close(true, context);
  win.runFrame();
  assert.equal(source.focusCalls.length, 0, "must not steal focus from open confirm dialog");
  assert.equal(doc.activeElement, alertButton);
  assert.equal(win.pendingFrames(), 0);
  assert.equal(win.observerCount(), 1);

  // 弹窗仍存在时 DOM 变化继续等待，不提前抢焦。
  win.notifyMutation();
  assert.equal(win.pendingFrames(), 0);
  assert.equal(source.focusCalls.length, 0);

  // 关闭弹窗后焦点丢失，等待最上层移除后按入口归还。
  doc.remove(alert);
  doc.activeElement = doc.body;
  win.notifyMutation();
  assert.equal(win.observerCount(), 0);
  assert.equal(win.pendingFrames(), 1);
  win.runFrame();
  assert.equal(source.focusCalls.length, 1);
  assert.equal(doc.activeElement, source);

  // 关闭弹窗后用户已把焦点移到新控件：保留用户意图，不抢焦点。
  const alert2 = doc.add({ attrs: { role: "alertdialog", "aria-modal": "true" } });
  doc.activeElement = alert2;
  controller.begin(makeOrigin("list", "session:a", source));
  controller.close(true, context);
  win.runFrame();
  assert.equal(win.observerCount(), 1);
  doc.remove(alert2);
  const userControl = doc.add({ tagName: "BUTTON" });
  doc.activeElement = userControl;
  win.notifyMutation();
  win.runFrame();
  assert.equal(source.focusCalls.length, 1);
  assert.equal(doc.activeElement, userControl);
  assert.equal(win.observerCount(), 0);
  assert.equal(win.pendingFrames(), 0);

  // 等待确认框期间打开新的详情入口/卸载：取消观察器且旧目标不抢焦。
  const alert3 = doc.add({ attrs: { role: "alertdialog", "aria-modal": "true" } });
  doc.activeElement = alert3;
  controller.begin(makeOrigin("list", "session:a", source));
  controller.close(true, context);
  win.runFrame();
  assert.equal(win.observerCount(), 1);
  const rowB = addRow(doc, "session:b");
  controller.begin(makeOrigin("list", "session:b", rowB));
  assert.equal(win.observerCount(), 0);
  doc.remove(alert3);
  win.notifyMutation();
  win.runFrame();
  assert.equal(rowB.focusCalls.length, 0, "new entry must wait for its own close");
  controller.close(true, context);
  win.runFrame();
  assert.equal(rowB.focusCalls.length, 1);
  assert.equal(source.focusCalls.length, 1);

  // 无 MutationObserver 时逐帧等待关闭，仍可取消。
  const fallback = setupController({ withObserver: false });
  const fallbackRow = addRow(fallback.doc, "session:f");
  const fallbackAlert = fallback.doc.add({
    attrs: { role: "dialog", "aria-modal": "true" },
  });
  fallback.doc.activeElement = fallbackAlert;
  fallback.controller.begin(makeOrigin("list", "session:f", fallbackRow));
  fallback.controller.close(true, { tab: "running" });
  fallback.win.runFrame();
  assert.equal(fallbackRow.focusCalls.length, 0);
  assert.equal(fallback.win.pendingFrames(), 1);
  fallback.controller.cancelReturn();
  assert.equal(fallback.win.pendingFrames(), 0);
  fallback.doc.remove(fallbackAlert);
  fallback.doc.activeElement = fallback.doc.body;
  fallback.win.runFrame();
  assert.equal(fallbackRow.focusCalls.length, 0);

  const fallbackAlert2 = fallback.doc.add({
    attrs: { role: "alertdialog" },
  });
  fallback.doc.activeElement = fallbackAlert2;
  fallback.controller.begin(makeOrigin("list", "session:f", fallbackRow));
  fallback.controller.close(true, { tab: "running" });
  fallback.win.runFrame();
  assert.equal(fallbackRow.focusCalls.length, 0);
  assert.equal(fallback.win.pendingFrames(), 1);
  fallback.doc.activeElement = fallback.doc.body;
  fallback.doc.remove(fallbackAlert2);
  fallback.win.runFrame();
  assert.equal(fallbackRow.focusCalls.length, 1);
  assert.equal(fallback.win.pendingFrames(), 0);
});

test("focus return retries briefly while the app shell is still inert or aria-hidden", () => {
  const { doc, win, controller } = setupController();
  const shell = doc.add({ attrs: { inert: "" } });
  const row = doc.addChild(shell, {
    attrs: { "data-run-id": "session:a" },
    dataset: { runId: "session:a" },
  });
  doc.addChild(shell, { tagName: "BUTTON", id: "tasks-tab-running" });
  const context = { tab: "running" };
  doc.activeElement = doc.body;

  // React 被动清理前，抽屉 DOM 已卸载但 app shell 仍短暂 inert：首帧不放弃，状态解除后归还。
  controller.begin(makeOrigin("list", "session:a", row));
  controller.close(true, context);
  assert.equal(win.pendingFrames(), 1);
  win.runFrame();
  assert.equal(row.focusCalls.length, 0);
  assert.equal(win.pendingFrames(), 1);
  shell.removeAttribute("inert");
  win.runFrame();
  assert.equal(row.focusCalls.length, 1);
  assert.equal(doc.activeElement, row);
  assert.equal(win.pendingFrames(), 0);

  // Radix 关闭后 aria-hidden 清理稍晚于首帧：同样等待且不抢新焦点。
  shell.setAttribute("aria-hidden", "true");
  doc.activeElement = doc.body;
  controller.begin(makeOrigin("list", "session:a", row));
  controller.close(true, context);
  win.runFrame();
  assert.equal(row.focusCalls.length, 1);
  assert.equal(win.pendingFrames(), 1);
  shell.removeAttribute("aria-hidden");
  win.runFrame();
  assert.equal(row.focusCalls.length, 2);
  assert.equal(doc.activeElement, row);

  // 重试可取消：之后解除阻塞也不会迟到归还。
  shell.setAttribute("inert", "");
  doc.activeElement = doc.body;
  controller.begin(makeOrigin("list", "session:a", row));
  controller.close(true, context);
  win.runFrame();
  assert.equal(win.pendingFrames(), 1);
  controller.cancelReturn();
  assert.equal(win.pendingFrames(), 0);
  shell.removeAttribute("inert");
  win.runFrame();
  assert.equal(row.focusCalls.length, 2);

  // 重试期间用户已经建立新焦点：立即停止，不回抢。
  shell.setAttribute("inert", "");
  doc.activeElement = doc.body;
  controller.begin(makeOrigin("list", "session:a", row));
  controller.close(true, context);
  win.runFrame();
  assert.equal(win.pendingFrames(), 1);
  const userControl = doc.addChild(shell, { tagName: "BUTTON" });
  doc.activeElement = userControl;
  win.runFrame();
  assert.equal(win.pendingFrames(), 0);
  assert.equal(doc.activeElement, userControl);
  assert.equal(row.focusCalls.length, 2);

  // 阻塞一直不解除时重试次数有限，最终停止轮询且不聚焦不可用目标。
  doc.remove(userControl);
  doc.activeElement = doc.body;
  controller.begin(makeOrigin("list", "session:a", row));
  controller.close(true, context);
  let steps = 0;
  while (win.pendingFrames() > 0 && steps < 100) {
    win.runFrame();
    steps += 1;
  }
  assert.ok(steps > 1 && steps <= 31, `bounded retries, got ${steps}`);
  assert.equal(win.pendingFrames(), 0);
  assert.equal(row.focusCalls.length, 2);

  // 常态无候选（没有行、页签与检索入口）首帧即结束，不会无限轮询。
  const empty = setupController();
  empty.controller.begin(makeOrigin("list", "session:missing"));
  empty.controller.close(true, { tab: "running" });
  empty.win.runFrame();
  assert.equal(empty.win.pendingFrames(), 0);
  assert.equal(empty.doc.activeElement, empty.doc.body);
});

test("direct list confirm fallback waits for modal close and returns to trigger, rebuilt row or current tab", () => {
  const direct = setupController({ withObserver: true });
  const tab = addTab(direct.doc, "running");
  const row = addRow(direct.doc, "session:direct");
  const action = direct.doc.addChild(row, { tagName: "BUTTON" });
  const context = { tab: "running", searchTrigger: null };
  const alert = direct.doc.add({
    attrs: { role: "alertdialog", "aria-modal": "true" },
  });
  const alertClose = direct.doc.addChild(alert, { tagName: "BUTTON" });
  direct.doc.activeElement = alertClose;

  // 列表行内取消按钮直接打开确认框；模态关闭前绝不抢焦，关闭后回到真实触发器。
  direct.controller.begin(createTaskListFocusOrigin("session:direct", { trigger: action }, direct.doc));
  direct.controller.close(true, context);
  direct.win.runFrame();
  assert.equal(action.focusCalls.length, 0);
  assert.equal(direct.win.observerCount(), 1);
  direct.doc.remove(alert);
  direct.doc.activeElement = direct.doc.body;
  direct.win.notifyMutation();
  direct.win.runFrame();
  assert.equal(action.focusCalls.length, 1);
  assert.equal(direct.doc.activeElement, action);

  // 关闭后 Dialog 已把有效焦点还到触发器：控制器尊重现值，不重复改焦。
  const valid = setupController({ withObserver: true });
  addTab(valid.doc, "running");
  const validRow = addRow(valid.doc, "session:valid");
  const validAction = valid.doc.addChild(validRow, { tagName: "BUTTON" });
  const validAlert = valid.doc.add({ attrs: { role: "alertdialog", "aria-modal": "true" } });
  const validClose = valid.doc.addChild(validAlert, { tagName: "BUTTON" });
  valid.doc.activeElement = validClose;
  valid.controller.begin(
    createTaskListFocusOrigin("session:valid", { trigger: validAction }, valid.doc),
  );
  valid.controller.close(true, context);
  valid.win.runFrame();
  valid.doc.remove(validAlert);
  valid.doc.activeElement = validAction;
  valid.win.notifyMutation();
  valid.win.runFrame();
  assert.equal(validAction.focusCalls.length, 0);
  assert.equal(valid.doc.activeElement, validAction);
  assert.equal(valid.win.observerCount(), 0);

  // 取消安全兜底：等待模态退出时取消后不再迟到归还。
  const cancelled = setupController({ withObserver: true });
  addTab(cancelled.doc, "running");
  const cancelRow = addRow(cancelled.doc, "session:cancel");
  const cancelAction = cancelled.doc.addChild(cancelRow, { tagName: "BUTTON" });
  const cancelAlert = cancelled.doc.add({ attrs: { role: "alertdialog", "aria-modal": "true" } });
  cancelled.doc.activeElement = cancelAlert;
  cancelled.controller.begin(
    createTaskListFocusOrigin("session:cancel", { trigger: cancelAction }, cancelled.doc),
  );
  cancelled.controller.close(true, context);
  cancelled.win.runFrame();
  cancelled.controller.cancelReturn();
  assert.equal(cancelled.win.observerCount(), 0);
  cancelled.doc.remove(cancelAlert);
  cancelled.doc.activeElement = cancelled.doc.body;
  cancelled.win.notifyMutation();
  cancelled.win.runFrame();
  assert.equal(cancelAction.focusCalls.length, 0);

  // 样本行整行消失（20s 后）：触发器与行都不可用，关闭确认框后落到当前页签而非 body。
  const gone = setupController({ withObserver: true });
  const goneTab = addTab(gone.doc, "running");
  const goneRow = addRow(gone.doc, "session:gone");
  const goneAction = gone.doc.addChild(goneRow, { tagName: "BUTTON" });
  const goneAlert = gone.doc.add({ attrs: { role: "alertdialog", "aria-modal": "true" } });
  const goneClose = gone.doc.addChild(goneAlert, { tagName: "BUTTON" });
  gone.doc.activeElement = goneClose;
  gone.controller.begin(createTaskListFocusOrigin("session:gone", { trigger: goneAction }, gone.doc));
  gone.doc.remove(goneRow);
  gone.doc.activeElement = goneClose;
  gone.controller.close(true, context);
  gone.win.runFrame();
  assert.equal(gone.win.observerCount(), 1);
  gone.doc.remove(goneAlert);
  gone.doc.activeElement = gone.doc.body;
  gone.win.notifyMutation();
  gone.win.runFrame();
  assert.equal(goneAction.focusCalls.length, 0);
  assert.equal(gone.doc.activeElement, goneTab);

  // 触发器随节点重建消失但同事项行仍在：回到重建/对应的行；行身份变化时回页签。
  const rebuilt = setupController({ withObserver: true });
  addTab(rebuilt.doc, "pending");
  const pendingRun = "lab-recheck-split-1-c0";
  const pendingRow = rebuilt.doc.add({
    attrs: { "data-run-id": pendingRun, "data-incident-id": "incident-retry" },
    dataset: { runId: pendingRun },
  });
  const pendingButton = rebuilt.doc.addChild(pendingRow, { tagName: "BUTTON" });
  const pendingAlert = rebuilt.doc.add({ attrs: { role: "alertdialog", "aria-modal": "true" } });
  const pendingClose = rebuilt.doc.addChild(pendingAlert, { tagName: "BUTTON" });
  rebuilt.doc.activeElement = pendingClose;
  rebuilt.controller.begin(
    createTaskListFocusOrigin(
      pendingRun,
      { trigger: pendingButton, incidentId: "incident-retry" },
      rebuilt.doc,
    ),
  );
  rebuilt.doc.remove(pendingRow);
  rebuilt.doc.activeElement = pendingClose;
  const rebuiltRow = rebuilt.doc.add({
    attrs: { "data-run-id": pendingRun, "data-incident-id": "incident-retry" },
    dataset: { runId: pendingRun },
  });
  rebuilt.controller.close(true, { tab: "pending", searchTrigger: null });
  rebuilt.win.runFrame();
  rebuilt.doc.remove(pendingAlert);
  rebuilt.doc.activeElement = rebuilt.doc.body;
  rebuilt.win.notifyMutation();
  rebuilt.win.runFrame();
  assert.equal(rebuilt.doc.activeElement, rebuiltRow);

  // 模态退出后用户已建立新焦点：直接列表确认框兜底同样不抢焦。
  const newFocus = setupController({ withObserver: true });
  addTab(newFocus.doc, "running");
  const nfRow = addRow(newFocus.doc, "session:nf");
  const nfAction = newFocus.doc.addChild(nfRow, { tagName: "BUTTON" });
  const nfAlert = newFocus.doc.add({ attrs: { role: "alertdialog", "aria-modal": "true" } });
  newFocus.doc.activeElement = nfAlert;
  newFocus.controller.begin(
    createTaskListFocusOrigin("session:nf", { trigger: nfAction }, newFocus.doc),
  );
  newFocus.controller.close(true, context);
  newFocus.win.runFrame();
  newFocus.doc.remove(nfAlert);
  const userControl = newFocus.doc.add({ tagName: "BUTTON" });
  newFocus.doc.activeElement = userControl;
  newFocus.win.notifyMutation();
  newFocus.win.runFrame();
  assert.equal(nfAction.focusCalls.length, 0);
  assert.equal(newFocus.doc.activeElement, userControl);
});

test("platform detail confirm path stays owned by drawer controller and returns to platform row", () => {
  const { doc, win, controller } = setupController({ withObserver: true });
  const platformRow = addPlatformRow(doc, "bilibili");
  const alert = doc.add({ attrs: { role: "alertdialog", "aria-modal": "true" } });
  doc.activeElement = alert;
  controller.begin(makeOrigin("platform", "session:p", null, { platform: "bilibili" }));
  controller.close(true, { tab: "running" });
  win.runFrame();
  assert.equal(platformRow.focusCalls.length, 0);
  assert.equal(win.observerCount(), 1);
  // 直接从列表确认框控制器关闭/取消不会覆盖抽屉控制器已记录的返回目标。
  const directController = createTaskFocusController({ window: win, document: doc });
  directController.close(true, { tab: "running" });
  win.runFrame();
  assert.equal(platformRow.focusCalls.length, 0);
  doc.remove(alert);
  doc.activeElement = doc.body;
  win.notifyMutation();
  win.runFrame();
  assert.equal(platformRow.focusCalls.length, 1);
  assert.equal(doc.activeElement, platformRow);
});

test("rebuild after starting or merge transition keeps origin and returns to the new row next close", () => {
  const { doc, win, controller } = setupController();
  addTab(doc, "running");
  const context = { tab: "running" };
  const oldRow = addRow(doc, "starting:room-1");
  const newRow = addRow(doc, "session:new-1");
  doc.activeElement = oldRow;
  controller.begin(createTaskListFocusOrigin("starting:room-1", { trigger: oldRow }, doc));
  assert.equal(win.pendingFrames(), 0);

  // 模拟 key 重建：旧抽屉卸载、新抽屉挂载后焦点进入新面板；父级更新选中 run id。
  controller.updateSelection("starting:room-1", "session:new-1");
  doc.remove(oldRow);
  const newPanel = doc.add({ tagName: "ASIDE", attrs: { role: "dialog", "aria-modal": "true" } });
  doc.activeElement = newPanel;
  assert.equal(win.pendingFrames(), 0, "rebuild must not schedule a return to the old row");
  assert.equal(oldRow.focusCalls.length, 0);

  controller.close(true, context);
  assert.equal(win.pendingFrames(), 1);
  // 关闭提交后旧抽屉卸载：面板从 DOM 移除，焦点回到 body，再由父级统一归还。
  doc.remove(newPanel);
  doc.activeElement = doc.body;
  win.runFrame();
  assert.equal(newRow.focusCalls.length, 1);
  assert.equal(oldRow.focusCalls.length, 0);
  assert.equal(doc.activeElement, newRow);

  // merge task -> session 同样保留来源并优先衔接后的行。
  const taskRow = addRow(doc, "task:m1");
  const mergedRow = addRow(doc, "session:m1");
  doc.activeElement = taskRow;
  controller.begin(createTaskListFocusOrigin("task:m1", { trigger: taskRow }, doc));
  controller.updateSelection("task:m1", "session:m1");
  doc.remove(taskRow);
  controller.close(true, context);
  win.runFrame();
  assert.equal(mergedRow.focusCalls.length, 1);
  assert.equal(doc.activeElement, mergedRow);

  // 衔接后的行未出现在当前列表（例如跨页签/虚拟化）时安全退到当前页签，不落 body。
  doc.remove(mergedRow);
  const historyTab = addTab(doc, "history");
  const historyRow = addRow(doc, "starting:room-2");
  doc.activeElement = historyRow;
  controller.begin(makeOrigin("list", "starting:room-2", historyRow));
  controller.updateSelection("starting:room-2", "session:missing");
  doc.remove(historyRow);
  controller.close(true, { tab: "history" });
  win.runFrame();
  assert.equal(doc.activeElement, historyTab);
});

test("platform detail entry close returns to platform row and honors the existing first-row fallback", () => {
  const { doc, win, controller } = setupController();
  const douyu = addPlatformRow(doc, "douyu");
  const bilibili = addPlatformRow(doc, "bilibili");
  const context = { tab: "running" };
  controller.begin(makeOrigin("platform", "session:p", null, { platform: "bilibili" }));
  controller.close(true, context);
  win.runFrame();
  assert.equal(bilibili.focusCalls.length, 1);
  assert.equal(doc.activeElement, bilibili);

  doc.remove(bilibili);
  controller.begin(makeOrigin("platform", "session:p", null, { platform: "bilibili" }));
  controller.close(true, context);
  win.runFrame();
  assert.equal(douyu.focusCalls.length, 1);
  assert.equal(doc.activeElement, douyu);
});

test("top layer and focus-loss guards are usable helpers", () => {
  const doc = createFakeDocument();
  const searchDialog = doc.add({ attrs: { role: "dialog", "aria-modal": "true" } });
  assert.equal(hasBlockingTopLayer(doc), true);
  doc.remove(searchDialog);
  assert.equal(hasBlockingTopLayer(doc), false);
  const nonModalDialog = doc.add({ attrs: { role: "dialog" } });
  assert.equal(hasBlockingTopLayer(doc), false);
  doc.remove(nonModalDialog);
  doc.activeElement = doc.body;
  assert.equal(shouldRestoreFocusAfterClose(doc), true);
  doc.activeElement = doc.documentElement;
  assert.equal(shouldRestoreFocusAfterClose(doc), true);
  const detached = doc.create({ connected: false });
  doc.activeElement = detached;
  assert.equal(shouldRestoreFocusAfterClose(doc), true);
  const button = doc.add({ tagName: "BUTTON" });
  doc.activeElement = button;
  assert.equal(shouldRestoreFocusAfterClose(doc), false);
});

test("platform return focus targets matching row then falls back safely", () => {
  const rows = [
    { dataset: { platformRow: "douyu" }, focused: false, focus() { this.focused = true; } },
    { dataset: { platformRow: "bilibili" }, focused: false, focus() { this.focused = true; } },
  ];
  assert.equal(platformReturnFocusRow(rows, "bilibili"), rows[1]);
  assert.equal(platformReturnFocusRow(rows, "missing"), rows[0]);
  assert.equal(platformReturnFocusRow(rows, null), rows[0]);
  assert.equal(platformReturnFocusRow([], "bilibili"), undefined);
});

test("shared Dialog focus restore clears stale targets and timers across body reuse, reopen, new focus and unmount", () => {
  const doc = createFakeDocument();
  const win = createFrameWindow();
  const dialog = createDialogFocusRestore({ window: win, document: doc });
  const buttonA = doc.add({ tagName: "BUTTON" });
  const buttonB = doc.add({ tagName: "BUTTON" });
  const dialogButton = doc.add({ tagName: "BUTTON" });

  doc.activeElement = buttonA;
  dialog.sync(true, true);
  doc.activeElement = dialogButton;
  dialog.sync(false, true);
  doc.activeElement = doc.body;
  assert.equal(win.pendingTimers(), 1);
  win.runTimer();
  assert.equal(buttonA.focusCalls.length, 1);
  assert.equal(doc.activeElement, buttonA);

  // 上一次目标 A 不能在 body 复用打开时泄漏。
  doc.activeElement = doc.body;
  dialog.sync(true, true);
  doc.activeElement = dialogButton;
  doc.activeElement = doc.body;
  dialog.sync(false, true);
  assert.equal(win.pendingTimers(), 0);
  win.runTimers(3);
  win.runFrames(3);
  assert.equal(buttonA.focusCalls.length, 1);
  assert.equal(doc.activeElement, doc.body);

  // 旧定时器未执行前重开：取消旧定时器并只记录/归还新目标 B。
  doc.activeElement = buttonA;
  dialog.sync(true, true);
  doc.activeElement = dialogButton;
  dialog.sync(false, true);
  assert.equal(win.pendingTimers(), 1);
  doc.activeElement = buttonB;
  dialog.sync(true, true);
  assert.equal(win.pendingTimers(), 0);
  doc.activeElement = dialogButton;
  dialog.sync(false, true);
  doc.activeElement = doc.body;
  assert.equal(win.pendingTimers(), 1);
  win.runTimer();
  assert.equal(buttonA.focusCalls.length, 1);
  assert.equal(buttonB.focusCalls.length, 1);
  assert.equal(doc.activeElement, buttonB);

  // 旧定时器待执行时快速重开并切换为外部独占（列表直开 restoreFocus=false）：旧目标/定时器都清除。
  doc.activeElement = buttonA;
  dialog.sync(true, true);
  doc.activeElement = dialogButton;
  dialog.sync(false, true);
  assert.equal(win.pendingTimers(), 1);
  dialog.sync(true, false);
  assert.equal(win.pendingTimers(), 0);
  doc.activeElement = doc.body;
  dialog.sync(false, false);
  win.runTimers(3);
  win.runFrames(3);
  assert.equal(buttonA.focusCalls.length, 1);

  // 自主/用户新焦点先建立时不再回抢。
  doc.activeElement = buttonA;
  dialog.sync(true, true);
  doc.activeElement = dialogButton;
  dialog.sync(false, true);
  const newControl = doc.add({ tagName: "BUTTON" });
  doc.activeElement = newControl;
  win.runTimer();
  assert.equal(buttonA.focusCalls.length, 1);
  assert.equal(doc.activeElement, newControl);

  // 卸载清理待执行定时器，不迟到聚焦。
  doc.activeElement = buttonA;
  dialog.sync(true, true);
  doc.activeElement = dialogButton;
  dialog.sync(false, true);
  dialog.dispose();
  assert.equal(win.pendingTimers(), 0);
  doc.activeElement = doc.body;
  win.runTimers(3);
  win.runFrames(3);
  assert.equal(buttonA.focusCalls.length, 1);
});

test("shared Dialog waits for its closing layer, yields to new top modal and keeps parent owner", () => {
  const doc = createFakeDocument();
  const win = createFrameWindow({ withObserver: true });
  const dialog = createDialogFocusRestore({ window: win, document: doc });
  const trigger = doc.add({ tagName: "BUTTON" });
  const alert = doc.add({
    attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "open" },
  });
  const alertButton = doc.addChild(alert, { tagName: "BUTTON" });

  doc.activeElement = trigger;
  dialog.sync(true, true);
  alert.setAttribute("data-state", "closed");
  doc.activeElement = alertButton;
  dialog.sync(false, true);
  win.runTimer();
  assert.equal(trigger.focusCalls.length, 0);
  assert.equal(win.observerCount(), 1);
  doc.remove(alert);
  win.notifyMutation();
  assert.equal(win.pendingFrames(), 1);
  win.runFrame();
  assert.equal(trigger.focusCalls.length, 1);
  assert.equal(doc.activeElement, trigger);
  assert.equal(win.observerCount(), 0);

  // 新顶层模态未包含目标时放弃归还，之后其关闭也不迟到抢焦。
  const otherModal = doc.add({
    attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "open" },
  });
  doc.activeElement = trigger;
  dialog.sync(true, true);
  doc.activeElement = otherModal;
  dialog.sync(false, true);
  win.runTimer();
  assert.equal(trigger.focusCalls.length, 1);
  doc.remove(otherModal);
  win.runTimers(3);
  win.runFrames(3);
  assert.equal(trigger.focusCalls.length, 1);

  // 目标位于仍打开的父模态（例如任务详情抽屉）内时允许归还，含 tabIndex=-1 的抽屉面板本身。
  const parent = doc.add({ attrs: { role: "dialog", "aria-modal": "true" } });
  const parentTrigger = doc.addChild(parent, { tagName: "BUTTON" });
  doc.activeElement = parentTrigger;
  dialog.sync(true, true);
  doc.activeElement = doc.body;
  dialog.sync(false, true);
  win.runTimer();
  assert.equal(parentTrigger.focusCalls.length, 1);
  assert.equal(doc.activeElement, parentTrigger);

  // 共享 Dialog 不全局放开负 tabindex：tabIndex=-1 的抽屉面板不能由 Dialog 直接捕获归还。
  const parentPanel = doc.addChild(parent, { tagName: "ASIDE", tabIndex: -1 });
  doc.activeElement = parentPanel;
  dialog.sync(true, true);
  doc.activeElement = doc.body;
  dialog.sync(false, true);
  win.runTimer();
  assert.equal(parentPanel.focusCalls.length, 0);
  assert.equal(doc.activeElement, doc.body);

  // restoreFocus=false 时由外部控制器独占，不捕获也不安排定时器。
  const ownedTrigger = doc.add({ tagName: "BUTTON" });
  doc.activeElement = ownedTrigger;
  dialog.sync(true, false);
  doc.activeElement = doc.body;
  dialog.sync(false, false);
  assert.equal(win.pendingTimers(), 0);
  win.runTimers(3);
  win.runFrames(3);
  assert.equal(ownedTrigger.focusCalls.length, 0);
});

test("shared Dialog waits briefly for transient inert or aria-hidden targets and stops for gone targets", () => {
  const doc = createFakeDocument();
  const win = createFrameWindow();
  const dialog = createDialogFocusRestore({ window: win, document: doc });
  const shell = doc.add({ attrs: {} });
  const trigger = doc.addChild(shell, { tagName: "BUTTON" });
  doc.activeElement = trigger;
  dialog.sync(true, true);
  shell.setAttribute("aria-hidden", "true");
  doc.activeElement = doc.body;
  dialog.sync(false, true);
  win.runTimer();
  assert.equal(trigger.focusCalls.length, 0);
  assert.equal(win.pendingFrames(), 1);
  win.runFrame();
  assert.equal(trigger.focusCalls.length, 0);
  assert.equal(win.pendingFrames(), 1);
  shell.removeAttribute("aria-hidden");
  win.runFrame();
  assert.equal(trigger.focusCalls.length, 1);
  assert.equal(doc.activeElement, trigger);

  const goneTrigger = doc.add({ tagName: "BUTTON" });
  doc.activeElement = goneTrigger;
  dialog.sync(true, true);
  doc.remove(goneTrigger);
  doc.activeElement = doc.body;
  dialog.sync(false, true);
  win.runTimer();
  assert.equal(win.pendingFrames(), 0);
  assert.equal(win.pendingTimers(), 0);
});

test("N-03 a 160ms dialog exit at 240fps does not consume transient focus retries", () => {
  for (const withObserver of [true, false]) {
    const doc = createFakeDocument();
    const win = createFrameWindow({ withObserver });
    const dialog = createDialogFocusRestore({ window: win, document: doc });
    const shell = doc.add({ attrs: {} });
    const trigger = doc.addChild(shell, { tagName: "BUTTON" });
    doc.activeElement = trigger;
    dialog.sync(true);
    const layer = doc.add({ attrs: { role: "alertdialog", "data-state": "closed" } });
    doc.activeElement = layer;
    dialog.sync(false);
    win.runTimer();
    win.runFrames(Math.ceil(0.16 * 240));
    assert.equal(trigger.focusCalls.length, 0);
    shell.setAttribute("aria-hidden", "true");
    doc.remove(layer);
    win.notifyMutation?.();
    win.runFrame();
    shell.removeAttribute("aria-hidden");
    win.runFrame();
    assert.equal(doc.activeElement, trigger);
    assert.equal(trigger.focusCalls.length, 1);
    assert.equal(win.pendingTimers(), 0);
    assert.equal(win.pendingFrames(), 0);
  }
});

test("shared Dialog closing-layer observer wait is bounded and cancelable", () => {
  const doc = createFakeDocument();
  const win = createFrameWindow({ withObserver: true });
  const dialog = createDialogFocusRestore({ window: win, document: doc });
  const trigger = doc.add({ tagName: "BUTTON" });
  const stuckAlert = doc.add({
    attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "open" },
  });
  const stuckButton = doc.addChild(stuckAlert, { tagName: "BUTTON" });
  doc.activeElement = trigger;
  dialog.sync(true, true);
  stuckAlert.setAttribute("data-state", "closed");
  doc.activeElement = stuckButton;
  dialog.sync(false, true);
  win.runTimer();
  assert.equal(win.observerCount(), 1);
  assert.equal(win.pendingTimers(), 1);
  assert.ok(win.lastDelay > 160 && win.lastDelay <= 1000);
  assert.equal(win.runFrames(60), 0, "observer path does not poll");
  win.runTimer();
  assert.equal(win.pendingTimers(), 0);
  assert.equal(win.pendingFrames(), 0);
  assert.equal(win.observerCount(), 0);
  assert.equal(trigger.focusCalls.length, 0);

  // 退场等待期间取消/卸载同样立即停止观察器与帧。
  stuckAlert.setAttribute("data-state", "open");
  doc.activeElement = trigger;
  dialog.sync(true, true);
  stuckAlert.setAttribute("data-state", "closed");
  doc.activeElement = stuckButton;
  dialog.sync(false, true);
  win.runTimer();
  assert.equal(win.observerCount(), 1);
  dialog.dispose();
  assert.equal(win.observerCount(), 0);
  assert.equal(win.pendingFrames(), 0);
  assert.equal(win.pendingTimers(), 0);
});

test("drawer confirm explicit trigger restores when mouse focus stays on panel/body/other control", () => {
  for (const order of ["timer-first", "frame-first"]) {
    for (const initialFocus of ["panel", "body", "other"]) {
      const { doc, win, taskController, dialog } = setupFocusPair({ withObserver: true });
      const runId = `session:drawer-${order}-${initialFocus}`;
      const panel = doc.add({
        tagName: "ASIDE",
        tabIndex: -1,
        attrs: { role: "dialog", "aria-modal": "true", "data-task-detail-drawer": runId },
      });
      const copyButton = doc.addChild(panel, { tagName: "BUTTON" });
      const retryButton = doc.addChild(panel, { tagName: "BUTTON" });
      const otherButton = doc.addChild(panel, { tagName: "BUTTON" });
      doc.activeElement =
        initialFocus === "panel" ? panel : initialFocus === "other" ? otherButton : doc.body;
      const alert = doc.add({
        attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "open" },
      });
      const alertButton = doc.addChild(alert, { tagName: "BUTTON" });
      dialog.sync(true, false);
      taskController.begin(createTaskDrawerFocusOrigin(runId, retryButton, doc));
      doc.activeElement = alertButton;
      taskController.close(true, { tab: "running" });
      alert.setAttribute("data-state", "closed");
      dialog.sync(false, false);
      runScheduledStep(win, order);
      doc.remove(alert);
      doc.activeElement = doc.body;
      win.notifyMutation();
      for (let index = 0; index < 3; index += 1) {
        runScheduledStep(win, order);
      }
      assert.equal(doc.activeElement, retryButton);
      assert.equal(retryButton.focusCalls.length, 1);
      assert.equal(panel.focusCalls.length, 0);
      assert.equal(copyButton.focusCalls.length, 0);
      assert.equal(otherButton.focusCalls.length, 0);
      assert.equal(win.pendingTimers(), 0);
      assert.equal(win.pendingFrames(), 0);
    }
  }
});

test("drawer confirm falls back to usable drawer control when trigger disappears or disables", () => {
  for (const failure of ["removed", "disabled", "rebuilt"]) {
    const { doc, win, taskController, dialog } = setupFocusPair({ withObserver: true });
    const runId = `session:drawer-fallback-${failure}`;
    const panel = doc.add({
      tagName: "ASIDE",
      tabIndex: -1,
      attrs: { role: "dialog", "aria-modal": "true", "data-task-detail-drawer": runId },
    });
    const fallbackButton = doc.addChild(panel, { tagName: "BUTTON" });
    const actionButton = doc.addChild(panel, { tagName: "BUTTON" });
    doc.activeElement = panel;
    dialog.sync(true, false);
    const origin = createTaskDrawerFocusOrigin(runId, actionButton, doc);
    taskController.begin(origin);
    const alert = doc.add({
      attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "open" },
    });
    const alertButton = doc.addChild(alert, { tagName: "BUTTON" });
    doc.activeElement = alertButton;
    if (failure === "removed") {
      doc.remove(actionButton);
    } else if (failure === "disabled") {
      actionButton.disabled = true;
    } else {
      doc.remove(actionButton);
      const rebuilt = doc.addChild(panel, { tagName: "BUTTON" });
      if (failure === "rebuilt") {
        // 另一个新按钮不是原触发器，不能用旧节点/面板负 tabindex 代替原按钮。
        rebuilt.disabled = false;
      }
    }
    taskController.close(true, { tab: "running" });
    alert.setAttribute("data-state", "closed");
    dialog.sync(false, false);
    win.runTimer();
    win.runFrame();
    doc.remove(alert);
    doc.activeElement = doc.body;
    win.notifyMutation();
    for (let index = 0; index < 3; index += 1) {
      win.runFrame();
      win.runTimer();
    }
    assert.equal(doc.activeElement, fallbackButton);
    assert.equal(fallbackButton.focusCalls.length, 1);
    assert.equal(panel.focusCalls.length, 0);
    assert.equal(actionButton.focusCalls.length, 0);
  }
});

test("drawer confirm yields to drawer close controller when drawer disappears in both timer/rAF orders", () => {
  for (const order of ["timer-first", "frame-first"]) {
    const { doc, win, taskController, dialog } = setupFocusPair({ withObserver: true });
    const drawerController = taskController;
    const confirmController = createTaskFocusController({ window: win, document: doc });
    const platformRow = addPlatformRow(doc, "bilibili");
    const runId = "session:drawer-gone";
    const panel = doc.add({
      tagName: "ASIDE",
      tabIndex: -1,
      attrs: { role: "dialog", "aria-modal": "true", "data-task-detail-drawer": runId },
    });
    const closeButton = doc.addChild(panel, { tagName: "BUTTON" });
    const retryButton = doc.addChild(panel, { tagName: "BUTTON" });
    const alert = doc.add({
      attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "open" },
    });
    const alertButton = doc.addChild(alert, { tagName: "BUTTON" });
    doc.activeElement = panel;
    dialog.sync(true, false);
    drawerController.begin(makeOrigin("platform", "session:p", null, { platform: "bilibili" }));
    confirmController.begin(createTaskDrawerFocusOrigin(runId, retryButton, doc));
    doc.activeElement = alertButton;
    // 确认框打开期间任务消失：抽屉面板与触发按钮卸载。
    doc.remove(panel);
    doc.activeElement = alertButton;
    drawerController.close(true, { tab: "running" });
    confirmController.close(true, { tab: "running" });
    alert.setAttribute("data-state", "closed");
    dialog.sync(false, false);
    runScheduledStep(win, order);
    doc.remove(alert);
    doc.activeElement = doc.body;
    win.notifyMutation();
    for (let index = 0; index < 3; index += 1) {
      runScheduledStep(win, order);
    }
    assert.equal(doc.activeElement, platformRow);
    assert.equal(platformRow.focusCalls.length, 1);
    assert.equal(retryButton.focusCalls.length, 0);
    assert.equal(closeButton.focusCalls.length, 0);
    assert.equal(win.pendingTimers(), 0);
    assert.equal(win.pendingFrames(), 0);
  }
});

test("drawer confirm origin follows rekeyed drawer and falls back to its usable control", () => {
  const doc = createFakeDocument();
  const win = createFrameWindow({ withObserver: true });
  const controller = createTaskFocusController({ window: win, document: doc });
  const oldPanel = doc.add({
    tagName: "ASIDE",
    tabIndex: -1,
    attrs: { role: "dialog", "aria-modal": "true", "data-task-detail-drawer": "starting:r1" },
  });
  const oldButton = doc.addChild(oldPanel, { tagName: "BUTTON" });
  doc.activeElement = oldPanel;
  controller.begin(createTaskDrawerFocusOrigin("starting:r1", oldButton, doc));
  controller.updateSelection("starting:r1", "session:r1");
  doc.remove(oldPanel);
  const newPanel = doc.add({
    tagName: "ASIDE",
    tabIndex: -1,
    attrs: { role: "dialog", "aria-modal": "true", "data-task-detail-drawer": "session:r1" },
  });
  const newCloseButton = doc.addChild(newPanel, { tagName: "BUTTON" });
  const alert = doc.add({
    attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "closed" },
  });
  doc.activeElement = alert;
  controller.close(true, { tab: "running" });
  win.runFrame();
  doc.remove(alert);
  doc.activeElement = doc.body;
  win.notifyMutation();
  win.runFrame();
  assert.equal(doc.activeElement, newCloseButton);
  assert.equal(newCloseButton.focusCalls.length, 1);
  assert.equal(newPanel.focusCalls.length, 0);
});

test("shared Dialog return and task controller combine safely for list-direct confirms in both timer/rAF orders", () => {
  for (const order of ["timer-first", "frame-first"]) {
    // 行保留：A 获焦时鼠标点 B，Dialog 不插手，只归还 B，不回到 A。
    const retained = setupFocusPair({ withObserver: true });
    const runId = "lab-recheck-split-1-c0";
    addTab(retained.doc, "pending");
    const rowA = retained.doc.add({
      attrs: { "data-run-id": runId, "data-incident-id": "incident-a" },
      dataset: { runId },
    });
    const triggerA = retained.doc.addChild(rowA, { tagName: "BUTTON" });
    const rowB = retained.doc.add({
      attrs: { "data-run-id": runId, "data-incident-id": "incident-b" },
      dataset: { runId },
    });
    const triggerB = retained.doc.addChild(rowB, { tagName: "BUTTON" });
    const alert = retained.doc.add({
      attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "open" },
    });
    const alertButton = retained.doc.addChild(alert, { tagName: "BUTTON" });
    retained.doc.activeElement = triggerA;
    retained.dialog.sync(true, false);
    retained.taskController.begin(
      createTaskListFocusOrigin(
        runId,
        { trigger: triggerB, incidentId: "incident-b" },
        retained.doc,
      ),
    );
    retained.doc.activeElement = alertButton;
    retained.taskController.close(true, { tab: "pending" });
    alert.setAttribute("data-state", "closed");
    retained.dialog.sync(false, false);
    runScheduledStep(retained.win, order);
    assert.equal(triggerB.focusCalls.length, 0);
    retained.doc.remove(alert);
    retained.doc.activeElement = retained.doc.body;
    retained.win.notifyMutation();
    for (let index = 0; index < 3; index += 1) {
      runScheduledStep(retained.win, order);
    }
    assert.equal(retained.doc.activeElement, triggerB);
    assert.equal(triggerA.focusCalls.length, 0);
    assert.equal(retained.win.pendingTimers(), 0);
    assert.equal(retained.win.pendingFrames(), 0);

    // 重开后的新焦点优先：A 仍获焦时再次打开，关闭后用户先聚焦新控件，不迟到回抢。
    const beforeReopen = triggerB.focusCalls.length;
    retained.doc.activeElement = triggerA;
    retained.dialog.sync(true, false);
    retained.taskController.begin(
      createTaskListFocusOrigin(
        runId,
        { trigger: triggerB, incidentId: "incident-b" },
        retained.doc,
      ),
    );
    retained.doc.activeElement = retained.doc.body;
    retained.taskController.close(true, { tab: "pending" });
    retained.dialog.sync(false, false);
    const newControl = retained.doc.add({ tagName: "BUTTON" });
    retained.doc.activeElement = newControl;
    for (let index = 0; index < 3; index += 1) {
      runScheduledStep(retained.win, order);
    }
    assert.equal(retained.doc.activeElement, newControl);
    assert.equal(triggerB.focusCalls.length, beforeReopen);
    assert.equal(triggerA.focusCalls.length, 0);

    // 行消失：同场另一事项 A 仍在也不得被旧控件定时器或回退路径拉回。
    const gone = setupFocusPair({ withObserver: true });
    const pendingTab = addTab(gone.doc, "pending");
    const goneRowA = gone.doc.add({
      attrs: { "data-run-id": runId, "data-incident-id": "incident-a" },
      dataset: { runId },
    });
    const goneTriggerA = gone.doc.addChild(goneRowA, { tagName: "BUTTON" });
    const goneRowB = gone.doc.add({
      attrs: { "data-run-id": runId, "data-incident-id": "incident-b" },
      dataset: { runId },
    });
    const goneTriggerB = gone.doc.addChild(goneRowB, { tagName: "BUTTON" });
    const goneAlert = gone.doc.add({
      attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "open" },
    });
    const goneAlertButton = gone.doc.addChild(goneAlert, { tagName: "BUTTON" });
    gone.doc.activeElement = goneTriggerA;
    gone.dialog.sync(true, false);
    gone.taskController.begin(
      createTaskListFocusOrigin(
        runId,
        { trigger: goneTriggerB, incidentId: "incident-b" },
        gone.doc,
      ),
    );
    gone.doc.activeElement = goneAlertButton;
    gone.taskController.close(true, { tab: "pending" });
    gone.doc.remove(goneRowB);
    gone.doc.activeElement = goneAlertButton;
    goneAlert.setAttribute("data-state", "closed");
    gone.dialog.sync(false, false);
    runScheduledStep(gone.win, order);
    gone.doc.remove(goneAlert);
    gone.doc.activeElement = gone.doc.body;
    gone.win.notifyMutation();
    for (let index = 0; index < 3; index += 1) {
      runScheduledStep(gone.win, order);
    }
    assert.equal(gone.doc.activeElement, pendingTab);
    assert.equal(goneTriggerA.focusCalls.length, 0);
    assert.equal(goneTriggerB.focusCalls.length, 0);
    assert.equal(gone.win.pendingTimers(), 0);
    assert.equal(gone.win.pendingFrames(), 0);
  }
});

test("shared Dialog and drawer controller keep platform detail confirm return in both timer/rAF orders", () => {
  for (const order of ["timer-first", "frame-first"]) {
    const { doc, win, taskController, dialog } = setupFocusPair({ withObserver: true });
    const platformRow = addPlatformRow(doc, "bilibili");
    const drawer = doc.add({ attrs: { role: "dialog", "aria-modal": "true" } });
    const drawerAction = doc.addChild(drawer, { tagName: "BUTTON" });
    const alert = doc.add({
      attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "open" },
    });
    const alertButton = doc.addChild(alert, { tagName: "BUTTON" });
    doc.activeElement = drawerAction;
    dialog.sync(true, true);
    taskController.begin(makeOrigin("platform", "session:p", null, { platform: "bilibili" }));
    doc.activeElement = alertButton;
    doc.remove(drawer);
    taskController.close(true, { tab: "running" });
    alert.setAttribute("data-state", "closed");
    dialog.sync(false, true);
    runScheduledStep(win, order);
    assert.equal(platformRow.focusCalls.length, 0);
    assert.equal(drawerAction.focusCalls.length, 0);
    doc.remove(alert);
    doc.activeElement = doc.body;
    win.notifyMutation();
    for (let index = 0; index < 3; index += 1) {
      runScheduledStep(win, order);
    }
    assert.equal(doc.activeElement, platformRow);
    assert.equal(platformRow.focusCalls.length, 1);
    assert.equal(drawerAction.focusCalls.length, 0);
    assert.equal(win.pendingTimers(), 0);
    assert.equal(win.pendingFrames(), 0);
  }
});

test("shared Dialog default return restores drawer action while the parent drawer stays open", () => {
  const { doc, win, dialog } = setupFocusPair({ withObserver: true });
  const parent = doc.add({ attrs: { role: "dialog", "aria-modal": "true" } });
  const action = doc.addChild(parent, { tagName: "BUTTON" });
  const alert = doc.add({
    attrs: { role: "alertdialog", "aria-modal": "true", "data-state": "open" },
  });
  const alertClose = doc.addChild(alert, { tagName: "BUTTON" });
  doc.activeElement = action;
  dialog.sync(true, true);
  doc.activeElement = alertClose;
  alert.setAttribute("data-state", "closed");
  dialog.sync(false, true);
  win.runTimer();
  assert.equal(win.observerCount(), 1);
  doc.remove(alert);
  win.notifyMutation();
  win.runFrame();
  assert.equal(doc.activeElement, action);
  assert.equal(action.focusCalls.length, 1);
});

test("row action trigger guard rejects disabled, loading, prevented and non-button clicks", () => {
  const child = {};
  const makeButton = (attrs = {}, options = {}) => ({
    tagName: "BUTTON",
    disabled: options.disabled ?? false,
    contains(node) {
      return node === this || node === child;
    },
    getAttribute(name) {
      return Object.prototype.hasOwnProperty.call(attrs, name) ? attrs[name] : null;
    },
  });
  const button = makeButton();
  assert.equal(
    resolveRowActionTrigger({ currentTarget: button, target: button, defaultPrevented: false }),
    button,
  );
  // 嵌套子元素冒泡与键盘激活都由真实按钮 currentTarget 承接。
  assert.equal(
    resolveRowActionTrigger({ currentTarget: button, target: child, defaultPrevented: false }),
    button,
  );
  assert.equal(
    resolveRowActionTrigger({ currentTarget: button, target: button, defaultPrevented: true }),
    null,
  );
  for (const blocked of [
    makeButton({}, { disabled: true }),
    makeButton({ disabled: "" }),
    makeButton({ "aria-disabled": "true" }),
    makeButton({ "aria-busy": "true" }),
  ]) {
    assert.equal(
      resolveRowActionTrigger({ currentTarget: blocked, target: blocked, defaultPrevented: false }),
      null,
    );
  }
  assert.equal(
    resolveRowActionTrigger({ currentTarget: button, target: {}, defaultPrevented: false }),
    null,
  );
  assert.equal(
    resolveRowActionTrigger({
      currentTarget: { tagName: "DIV", getAttribute: () => null },
      target: {},
      defaultPrevented: false,
    }),
    null,
  );
});

test("task page owns cross-rebuild focus origin recording and safe closure wiring", () => {
  const tasksPage = read("../src/features/tasks/TasksPage.tsx");
  const actions = read("../src/features/tasks/TaskActions.tsx");
  const drawer = read("../src/features/tasks/TaskDetailDrawer.tsx");
  const rows = read("../src/features/tasks/TaskListRows.tsx");
  const overview = read("../src/features/tasks/PlatformOverview.tsx");
  const focus = read("../src/features/tasks/taskFocus.ts");
  const dialog = read("../src/components/arc/dialog/dialog.tsx");
  const dialogFocus = read("../src/components/arc/dialog/dialogFocus.ts");
  const focusTarget = read("../src/components/arc/dialog/focusTarget.ts");
  const controls = read("../src/components/ui/Controls.tsx");

  // 保留 key 以保持选择/时间线/数据重置语义，但焦点记录与归还由父级统一管理。
  assert.match(tasksPage, /key=\{selected\.id\}/);
  assert.doesNotMatch(tasksPage, /<TaskDetailDrawer[\s\S]{0,500}restoreFocus=/);
  assert.doesNotMatch(tasksPage, /platformReturnRef|platformFocusFrameRef|schedulePlatformFocusReturn/);
  assert.match(tasksPage, /createTaskFocusController\(/);
  assert.doesNotMatch(tasksPage, /focusPreviousElement|focusTarget\s*:/);
  assert.doesNotMatch(drawer, /previous\.focus|focusPreviousElement/);
  assert.doesNotMatch(focus, /focusTarget\s*:|options\.focusTarget|clearOrigin|hasOrigin|hasPendingReturn/);

  // 共享 Dialog 统一归还；有显式来源的确认框由 confirmFocusController 独占，无来源兼容路径保留 Dialog 归还。
  assert.match(tasksPage, /confirmFocusOwnedRef\.current = Boolean\(source\)/);
  assert.match(tasksPage, /restoreFocus=\{!confirmFocusOwnedRef\.current\}/);
  assert.match(actions, /restoreFocus=\{restoreFocus\}/);
  assert.match(actions, /restoreFocus\?: boolean/);
  assert.match(dialog, /createDialogFocusRestore\(\)/);
  assert.match(dialog, /focusRestore\.sync\(open, restoreFocus\)/);
  assert.match(dialog, /focusRestore\.dispose\(\)/);
  assert.match(dialog, /restoreFocus = true/);
  assert.match(dialogFocus, /createDialogFocusRestore/);

  // 行内按钮不再由外层 span 委托；统一经真实按钮事件与禁用/加载/阻止态守卫。
  assert.doesNotMatch(rows, /function ActionTrigger/);
  assert.match(rows, /resolveRowActionTrigger\(event\)/);
  assert.match(rows, /onClick=\{rowButtonClick/);
  assert.match(controls, /onClick\?: \(event: ReactMouseEvent<HTMLButtonElement>\) => void/);
  assert.match(controls, /event\.defaultPrevented/);
  assert.match(controls, /disabled \|\| loading \|\| ariaDisabled/);

  const list = read("../src/features/tasks/TaskList.tsx");
  const openStart = tasksPage.indexOf("const openRun = useCallback");
  const openFromPlatformStart = tasksPage.indexOf("const openRunFromPlatform = useCallback");
  const closeReturnStart = tasksPage.indexOf("const closeRunDrawer = useCallback");
  const locateStart = tasksPage.indexOf("const locateHit = useCallback");
  const locateEnd = tasksPage.indexOf("const acquireActionLock", locateStart);
  assert.ok(openStart > 0 && openFromPlatformStart > openStart);
  assert.ok(locateStart > 0 && locateEnd > locateStart);
  const openBody = tasksPage.slice(openStart, openFromPlatformStart);
  assert.match(openBody, /focusController\.begin\(createTaskListFocusOrigin\(runId, source\)\)/);
  assert.match(openBody, /startingHandoffRef\.current = createStartingHandoffMemory\(\)/);
  for (const [start, end, label, entry] of [
    [openFromPlatformStart, closeReturnStart, "openRunFromPlatform", "platform"],
    [locateStart, locateEnd, "locateHit", "search"],
  ]) {
    const body = tasksPage.slice(start, end);
    assert.match(body, /focusController\.begin\(\{/, `${label} must record focus origin`);
    assert.match(body, new RegExp(`entry: "${entry}"`));
    assert.match(
      body,
      /startingHandoffRef\.current = createStartingHandoffMemory\(\)/,
      `${label} must reset starting handoff memory`,
    );
  }
  assert.doesNotMatch(tasksPage, /captureTaskFocusSource/);
  assert.match(
    tasksPage.slice(openFromPlatformStart, closeReturnStart),
    /platform: run\?\.room\?\.platform \?\? null[\s\S]*incidentId: null/,
  );
  assert.match(tasksPage.slice(locateStart, locateEnd), /incidentId: null/);

  // 列表显式传递实际触发器与待处理事项身份，父级再按身份记录/归还。
  assert.match(rows, /incidentId: incident\.id/);
  assert.match(rows, /onOpenRun\(run\.id, \{ trigger, incidentId: incident\.id \}\)/);
  assert.match(
    rows,
    /onRetryTask\(retryableAction\.task, run, \{ trigger, incidentId: incident\.id \}\)/,
  );
  assert.match(rows, /onClick=\{\(event\) => onOpen\(event\.currentTarget\)\}/);
  assert.match(rows, /onClick=\{\(event\) => openRun\?\.\(event\.currentTarget\)\}/);
  assert.match(list, /onOpenRun\(run\.id, \{ trigger \}\)/);
  assert.match(list, /onStopRecording\(run, \{ trigger \}\)/);
  assert.match(list, /onCancelTask\(run, task, \{ trigger \}\)/);
  assert.match(list, /onRetryTask\(task, run, \{ trigger \}\)/);

  // 列表直接打开取消/重试等确认框时使用独立可取消兜底，不覆盖抽屉返回目标。
  assert.match(tasksPage, /const confirmFocusControllerRef/);
  assert.match(tasksPage, /const armListConfirmFocus/);
  assert.match(tasksPage, /armListConfirmFocus\(run\.id, source\)/);
  assert.match(tasksPage, /armListConfirmFocus\(owner\.id, source\)/);
  assert.match(tasksPage, /confirmFocusController\.close\(true, \{ tab: tabRef\.current, searchTrigger \}\)/);
  assert.match(tasksPage, /confirmFocusController\.dispose\(\)/);
  assert.match(tasksPage, /createTaskDrawerFocusOrigin\(runId, source\.trigger \?\? null\)/);
  assert.match(tasksPage, /createTaskListFocusOrigin\(runId, source\)/);
  assert.match(tasksPage, /source\.drawer/);
  assert.match(tasksPage, /confirmFocusController\.updateSelection\(previousSelection, transition\.selectedId\)/);
  assert.match(tasksPage, /drawer: true/);
  assert.match(drawer, /data-task-detail-drawer=\{run\.id\}/);
  assert.match(drawer, /drawerActionClick/);
  assert.match(drawer, /resolveRowActionTrigger\(event\)/);
  assert.match(focus, /createTaskDrawerFocusOrigin/);
  assert.match(focus, /data-task-detail-drawer/);

  const transitionAt = tasksPage.indexOf("focusController.updateSelection(previousSelection, transition.selectedId)");
  const selectionAt = tasksPage.indexOf("setSelectedId(transition.selectedId)");
  assert.ok(transitionAt > 0 && selectionAt > transitionAt, "transition updates origin run id before selection");

  const selectionStart = tasksPage.indexOf("const clearRunSelection = useCallback");
  const selectionEnd = tasksPage.indexOf("useEffect(() => {", selectionStart);
  assert.ok(selectionStart > 0 && selectionEnd > selectionStart);
  const selectionBody = tasksPage.slice(selectionStart, selectionEnd);
  assert.match(selectionBody, /setSelectedId\(null\)/);
  assert.match(selectionBody, /setLocatedEventId\(undefined\)/);
  assert.match(selectionBody, /startingHandoffRef\.current = createStartingHandoffMemory\(\)/);
  assert.match(selectionBody, /focusController\.close\(/);

  const closeStart = tasksPage.indexOf("const closeRunDrawer = useCallback");
  const closeEnd = tasksPage.indexOf("}, [clearRunSelection]);", closeStart);
  assert.ok(closeStart > 0 && closeEnd > closeStart);
  assert.match(tasksPage.slice(closeStart, closeEnd), /clearRunSelection\(true\)/);
  assert.match(tasksPage, /focusController\.dispose\(\)/);
  assert.match(tasksPage, /onDetailOpen=\{cancelTaskFocusReturn\}/);
  assert.match(tasksPage, /focusController\.cancelReturn\(\)/);
  assert.match(tasksPage, /const refresh = async \(\) => \{\s*cancelTaskFocusReturn\(\);/);

  // 用户主动筛选/刷新/搜索/打开平台抽屉取消旧归还，自动关闭依据原因决定是否归还。
  const filtersStart = tasksPage.indexOf("const changeFilters = useCallback");
  const tabStart = tasksPage.indexOf("const changeTab = useCallback");
  const clearFiltersStart = tasksPage.indexOf("const clearFilters = useCallback");
  assert.match(tasksPage.slice(filtersStart, tabStart), /cancelTaskFocusReturn\(\)/);
  assert.match(tasksPage.slice(tabStart, clearFiltersStart), /cancelTaskFocusReturn\(\)/);
  assert.match(
    tasksPage,
    /onClick=\{\(\) => \{\s*cancelTaskFocusReturn\(\);\s*setSearchOpen\(true\);\s*\}\}/,
  );
  const effectStart = tasksPage.indexOf("const reason = selectionAutoCloseReason(");
  const effectEnd = tasksPage.indexOf(
    "}, [filters.platform, filters.roomId, selected, selectedId, clearRunSelection]);",
    effectStart,
  );
  assert.ok(effectStart > 0 && effectEnd > effectStart);
  const effect = tasksPage.slice(effectStart, effectEnd);
  assert.match(effect, /selectionAutoCloseReason\(/);
  assert.match(effect, /clearRunSelection\(selectionAutoCloseReturnsPlatformFocus\(reason\)\)/);
  assert.doesNotMatch(effect, /closeRunDrawer/);

  // 抽屉不再自行捕获/恢复/取消焦点帧，死取消代码清除，但模态焦点陷阱和分层键盘保留。
  assert.doesNotMatch(drawer, /restoreFocus|previousFocusRef|restoreFrame|focusTrapSetup/);
  assert.doesNotMatch(drawer, /requestAnimationFrame|cancelAnimationFrame/);
  assert.match(drawer, /activateFocusTrap\(panel\)/);
  assert.match(drawer, /panel\.focus\(\{ preventScroll: true \}\)/);
  assert.match(rows, /data-run-id=\{run\?\.id\}[\s\S]{0,80}data-incident-id=\{incident\.id\}/);
  assert.match(overview, /onDetailOpen\?\.\(\)/);
  assert.match(overview, /hasBlockingTopLayer\(document\)[\s\S]*shouldRestoreFocusAfterClose\(document\)/);
  assert.match(focus, /export function createTaskFocusController/);
  assert.match(focus, /export \{ isUsableFocusTarget, shouldRestoreFocusAfterClose \}/);
  assert.doesNotMatch(focus, /function isUsableFocusTarget/);
  assert.match(focusTarget, /export function isUsableFocusTarget/);
  assert.match(focusTarget, /export function resolveTopLayerState/);
});
