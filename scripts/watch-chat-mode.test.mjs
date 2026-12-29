import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import {
  visibleChatRooms,
  chatLayoutKey,
  chatLayoutTree,
  selectSingleListPlacement,
  singleListCanvasVisible,
  toggleSingleList,
} from "../src/features/watch/watchChatMode.ts";
import { buildTree, portraitTree } from "../src/features/watch/split.ts";

const read = (path) => readFileSync(new URL("../src/" + path, import.meta.url), "utf8");
const watch = read("features/watch/WatchPage.tsx");
const panel = read("features/watch/DanmakuSettingsPanel.tsx");

test("SOOP 分屏换位、替换及恢复时仅保留可见旧平台的弹幕", () => {
  const all = ["bilibili", "douyin", "douyu", "huya"];
  const live = new Set([...all, "s1", "s2", "unknown"]);
  const rooms = (order) => [...visibleChatRooms(order, live, id =>
    all.includes(id) ? id : id.startsWith("s") ? "soop" : undefined)];
  for (const id of all) {
    assert.deepEqual(rooms(["s1", id, null, "s2"]), [id]);
    assert.deepEqual(rooms([id, "s1", "s2", null]), [id]);
  }
  assert.deepEqual(rooms(["s1", "s2", null, "unknown"]), []);
  assert.deepEqual(rooms(all), all);
  live.delete("huya");
  assert.deepEqual(rooms(all), all.slice(0, 3));
});

test("单路右侧与画内按钮互斥切换，点已启用按钮关闭，明确选位置保持开启", () => {
  const cases = [
    [{ enabled: false, mode: "right" }, "right", { enabled: true, mode: "right" }],
    [{ enabled: false, mode: "right" }, "inside", { enabled: true, mode: "inside" }],
    [{ enabled: false, mode: "inside" }, "inside", { enabled: true, mode: "inside" }],
    [{ enabled: true, mode: "right" }, "inside", { enabled: true, mode: "inside" }],
    [{ enabled: true, mode: "inside" }, "right", { enabled: true, mode: "right" }],
    [{ enabled: true, mode: "right" }, "right", { enabled: false, mode: "right" }],
    [{ enabled: true, mode: "inside" }, "inside", { enabled: false, mode: "inside" }],
  ];
  for (const [current, action, expected] of cases) {
    assert.deepEqual(toggleSingleList(current, action), expected);
  }
  for (const placement of ["right", "inside"]) {
    assert.deepEqual(selectSingleListPlacement(placement), { enabled: true, mode: placement });
  }
  // 任一状态最多只有一个位置生效。
  for (const current of [
    { enabled: true, mode: "right" },
    { enabled: true, mode: "inside" },
    { enabled: false, mode: "right" },
    { enabled: false, mode: "inside" },
  ]) {
    const right = current.enabled && current.mode === "right";
    const inside = current.enabled && current.mode === "inside";
    assert.equal(right && inside, false);
  }
});

test("新增第三、四格预览与实际共用同一布局选择", () => {
  for (const columns of [false, true]) {
    for (const count of [3, 4]) {
      const expected = columns ? portraitTree(count) : buildTree(count);
      assert.deepEqual(chatLayoutTree(count, columns), expected);
      // 预览用「增加后的格数」调用同一函数，实际布局也在提交后用同一函数。
      assert.deepEqual(chatLayoutTree(count - 1 + 1, columns), expected);
    }
  }
  assert.deepEqual(chatLayoutTree(3, true), portraitTree(3));
  assert.notDeepEqual(chatLayoutTree(3, true), buildTree(3));
  assert.deepEqual(chatLayoutTree(4, true), portraitTree(4));
  assert.notDeepEqual(chatLayoutTree(4, true), buildTree(4));
  assert.deepEqual(chatLayoutTree(3, false), buildTree(3));
  assert.deepEqual(chatLayoutTree(4, false), buildTree(4));
  assert.deepEqual(chatLayoutTree(1, true), buildTree(1));

  assert.match(watch, /const effectiveTree = leafCount\(tree\) === count \? tree : chatLayoutTree\(count, columnChat\);/);
  assert.match(watch, /if \(leafCount\(tree\) !== count\) setTree\(chatLayoutTree\(count, columnChat\)\);/);
  assert.match(watch, /<MiniLayout tree=\{effectiveTree\} target=\{index\} \/>/);
  assert.match(watch, /<MiniLayout tree=\{chatLayoutTree\(count \+ 1, columnChat\)\} target=\{count\} \/>/);
  assert.doesNotMatch(watch, /buildTree\(count \+ 1\)/);
});

test("单路工具栏保留右侧按钮并新增画内入口，设置只提供右侧和画内", () => {
  // 保留现有脚本对 showList 的检查与单路逐房间判断。
  assert.match(watch, /const showList = single && danmakuList;/);
  assert.match(watch, /const listInside = showList && danmakuListMode === "inside";/);
  assert.match(watch, /const showRightList = showList && !listInside;/);
  assert.match(watch, /onClick=\{\(\) => toggleSingleListAt\("right"\)\}/);
  assert.match(watch, /onClick=\{\(\) => toggleSingleListAt\("inside"\)\}/);
  assert.match(watch, /<MessageSquareText size=\{16\} aria-hidden \/>/);
  assert.match(watch, /<Captions size=\{16\} aria-hidden \/>/);
  assert.match(watch, /aria-pressed=\{showRightList\}/);
  assert.match(watch, /aria-pressed=\{listInside\}/);
  assert.match(watch, /"watch\.danmakuList\.inside"/);
  assert.match(watch, /"watch\.danmakuList\.insideClose"/);
  // 单路两个工具栏按钮只动单路偏好，不误开多路分列开关。
  const toggle = watch.slice(watch.indexOf("const toggleSingleListAt"), watch.indexOf("// 版式树的叶子数必须与格数一致"));
  assert.match(toggle, /toggleSingleList\(/);
  assert.match(toggle, /setDanmakuListMode\(next\.mode\)/);
  assert.match(toggle, /setDanmakuList\(next\.enabled\)/);
  assert.doesNotMatch(toggle, /setColumnChat/);

  // 单路设置入口带 single 标记，只显示右侧/画内两项。
  assert.match(watch, /single: true,/);
  assert.match(watch, /onSinglePlacement,/);
  assert.match(watch, /placement: singleInside \? "inside" : "auto",/);
  assert.match(panel, /const SINGLE_PLACEMENTS = \["right", "inside"\] as const;/);
  assert.match(panel, /onChange=\{\(next\) => column\.onSinglePlacement\?\.\(next\)\}/);
  const singleBranchStart = panel.indexOf("if (column.single) {");
  const singleBranchEnd = panel.indexOf("\n  }\n  return (", singleBranchStart);
  assert.ok(singleBranchStart > 0 && singleBranchEnd > singleBranchStart);
  const singleBranch = panel.slice(singleBranchStart, singleBranchEnd);
  assert.match(singleBranch, /SINGLE_PLACEMENTS\.map/);
  assert.match(singleBranch, /watch\.columnChat\.singlePlacement/);
  assert.match(singleBranch, /watch\.columnChat\.contrastSingle/);
  assert.doesNotMatch(singleBranch, /below|watch\.columnChat\.placement/);
  assert.match(panel, /\["auto", "inside", "below"\] as const/);
});

test("单路右栏不触发 onAspect，画内复用 Player 契约与同一订阅并保留历史", () => {
  assert.doesNotMatch(watch, /PlayerColumnChat/);
  assert.match(watch, /\.\.\.\(columns \? \{ onAspect: setAspect \} : \{\}\),/);
  assert.doesNotMatch(watch, /columns \|\| singleInside \? \{ onAspect: setAspect \}/);
  assert.match(watch, /const singleInside = !columns && listInside;/);
  assert.match(watch, /const inside = columnInside \|\| singleInside;/);
  assert.match(watch, /const keepHistory = columns \|\| \(count === 1 && danmaku\);/);
  assert.match(watch, /live\.setHistoryEnabled\(keepHistory\)/);
  assert.match(watch, /if \(danmaku\) return live\.connect\(onDanmakuBatch\);/);
  assert.match(watch, /const danmaku = supportsChat && \(columns \|\| showList \|\| showOverlay\);/);
  // 画内开关打开期间暂停飘屏，隐藏也不恢复；切模式不改偏好或重建播放器。
  assert.match(watch, /danmakuEnabled=\{inside \? !hidden : showOverlay\}/);
  assert.match(watch, /onToggleDanmaku=\{!supportsChat \? undefined : inside \? \(\) => \{\s+reader\.move\(null\);\s+setHidden\(!hidden\);/);
  assert.match(watch, /messages: inside && !hidden \? messages : undefined,/);
  assert.match(watch, /<Player\s+key=\{sourceKey\}/);
  assert.match(watch, /<DanmakuCanvas live=\{live\} enabled=\{showOverlay\}/);
  assert.match(watch, /<DanmakuList\s+live=\{live\}/);
  assert.match(watch, /\{rightListOpen && \(/);
});

test("单路画内打开期间始终不飘屏，隐藏不显示列表或额外错误条并保留消息缓存，关闭后才恢复画布偏好", () => {
  // 隐藏状态不参与画布判断：画内位置打开时始终关闭飘屏。
  assert.equal(singleListCanvasVisible(true, true, true, true), false);
  assert.equal(singleListCanvasVisible(true, true, false, true), false);
  assert.equal(singleListCanvasVisible(true, true, true, false), false);
  // 右侧列表沿用本列表的临时飘屏开关，不改原画布偏好。
  assert.equal(singleListCanvasVisible(true, false, true, false), true);
  assert.equal(singleListCanvasVisible(true, false, false, true), false);
  // 关闭总开关后恢复之前保存的画布偏好。
  assert.equal(singleListCanvasVisible(false, false, true, true), true);
  assert.equal(singleListCanvasVisible(false, false, true, false), false);

  assert.match(watch, /: singleListCanvasVisible\(showList, singleInside, overlayWithList, overlayEnabled\);/);
  assert.doesNotMatch(watch, /hidden && overlayEnabled/);
  assert.match(watch, /messages: inside && !hidden \? messages : undefined,/);
  assert.match(watch, /const keepHistory = columns \|\| \(count === 1 && danmaku\);/);
  const noticeStart = watch.indexOf("const chatNoticeVisible");
  const noticeEnd = watch.indexOf("const name =", noticeStart);
  assert.ok(noticeStart > 0 && noticeEnd > noticeStart);
  const notice = watch.slice(noticeStart, noticeEnd);
  assert.match(notice, /: singleInside\s+\? hidden \|\| showSingleChat\s+: rightListOpen;/);
  assert.doesNotMatch(notice, /showSingleChat && !hidden|hidden && overlayEnabled/);
});

test("单路开关与模式本机记忆，兼容旧 danmakuList 偏好且与多路开关分离", async (t) => {
  const original = Object.getOwnPropertyDescriptor(globalThis, "window");
  const memory = new Map();
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: { localStorage: {
      getItem: key => memory.get(key) ?? null,
      setItem: (key, value) => memory.set(key, value),
      removeItem: key => memory.delete(key),
    } },
  });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, "window", original);
    else delete globalThis.window;
  });
  const fresh = async key => (await import("../src/lib/watchPrefs.ts?chat=" + key)).useWatchPrefs.getState();

  // 旧版本只存 danmakuList，没有模式字段时仍按右侧恢复。
  memory.set("omnirec.watch", JSON.stringify({ state: { compact: false, danmakuList: true }, version: 0 }));
  const legacy = await fresh(1);
  assert.equal(legacy.danmakuList, true);
  assert.equal(legacy.danmakuListMode, "right");
  assert.equal(legacy.columnChat, false);

  legacy.setColumnChat(true);
  legacy.setDanmakuListMode("inside");
  legacy.setDanmakuList(true);
  legacy.setChatContrast("strong");
  const inside = await fresh(2);
  assert.equal(inside.danmakuList, true);
  assert.equal(inside.danmakuListMode, "inside");
  assert.equal(inside.columnChat, true);
  assert.equal(inside.chatContrast, "strong");

  // 提交进入多路只清单路启用；模式保留，返回一路需手动重新开启；分列随退出多路清除。
  for (const count of [2, 3, 4]) inside.applyCellCount(count);
  const multi = await fresh(3);
  assert.equal(multi.danmakuList, false);
  assert.equal(multi.danmakuListMode, "inside");
  assert.equal(multi.columnChat, true);
  multi.applyCellCount(1);
  const back = await fresh(4);
  assert.equal(back.danmakuList, false);
  assert.equal(back.danmakuListMode, "inside");
  assert.equal(back.columnChat, false);
  assert.equal(back.compact, false);

  // 无格或单路等待异步占位时保留已开启的偏好和模式。
  back.setDanmakuList(true);
  back.applyCellCount(0);
  back.applyCellCount(1);
  const single = await fresh(5);
  assert.equal(single.danmakuList, true);
  assert.equal(single.danmakuListMode, "inside");
  // 两种开关互不误开。
  single.setColumnChat(true);
  const separated = await fresh(6);
  assert.equal(separated.danmakuList, true);
  assert.equal(separated.danmakuListMode, "inside");
  assert.equal(separated.columnChat, true);
  separated.setDanmakuListMode("right");
  separated.setDanmakuList(false);
  const closed = await fresh(7);
  assert.equal(closed.danmakuList, false);
  assert.equal(closed.danmakuListMode, "right");
  assert.equal(closed.columnChat, true);
});

test("切布局、切单路位置与占位变化会触发阅读和临时状态清理，列宽拖动保持", () => {
  const key = (columns, count, variant, singleList, listInside) =>
    chatLayoutKey({ columns, count, variant, singleList, listInside });
  assert.equal(key(true, 3, "portrait", false, false), "columns:3:portrait");
  assert.notEqual(key(true, 3, "portrait", false, false), key(true, 4, "portrait", false, false));
  assert.notEqual(key(true, 3, "portrait", false, false), key(true, 3, "default", false, false));
  assert.equal(key(false, 1, "default", true, true), "single:inside");
  assert.equal(key(false, 1, "default", true, false), "single:right");
  assert.notEqual(key(false, 1, "default", true, true), key(false, 1, "default", true, false));
  assert.equal(key(false, 1, "default", false, false), "");
  // 同一个布局标识不受窗口全屏、紧凑、列宽比例影响（这些不进入标识）。
  assert.equal(key(true, 2, "default", true, false), key(true, 2, "default", false, true));

  assert.match(watch, /const chatKey = chatLayoutKey\(\{/);
  assert.match(watch, /variant: layoutVariant\(effectiveTree\),/);
  assert.match(watch, /chatLayoutKey=\{chatKey\}/);
  const resetStart = watch.indexOf("// 切布局、切单路位置或开关列表时清理阅读与临时状态");
  const resetEnd = watch.indexOf("const read = useCallback", resetStart);
  assert.ok(resetStart > 0 && resetEnd > resetStart);
  const reset = watch.slice(resetStart, resetEnd);
  for (const call of [
    'setPlacement("auto")',
    "setHidden(false)",
    "setFolded(false)",
    "setDockOverlay(false)",
    "setOverlayWithList(false)",
    "if (!columns) setAspect(0)",
    "reader.move(null)",
  ]) {
    assert.ok(reset.includes(call), "reset should include " + call);
  }
  assert.match(reset, /\}, \[chatLayoutKey, columns, reader\]\);/);
  // 多路分列仍只在左右/竖排可用，单路按钮仅在 single 时渲染。
  assert.match(watch, /const columnsAvailable = hasChat && count >= 2 && isColumnLayout\(effectiveTree\);/);
  assert.match(watch, /const columns = columnsAvailable && columnChat;/);
  assert.match(watch, /\{single && \(\s+<>\s+<button\s+ref=\{listButton\}/);
});
