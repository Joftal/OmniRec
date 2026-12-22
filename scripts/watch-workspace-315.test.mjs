import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { createWorkspaceFullscreen } from "../src/features/watch/workspaceFullscreen.ts";
import { createViewSnapshots } from "../src/features/watch/watchMount.ts";
import { createReadingAnchor } from "../src/features/watch/liveDanmaku.ts";
import { listenForDrag } from "../src/features/watch/pointerDrag.ts";
import { layerHandlesKey } from "../src/lib/keyboard.ts";
import { MIN_CELL_WIDTH, computeLayout, portraitTree, updateRatio } from "../src/features/watch/split.ts";

const source = (file) => readFileSync(new URL("../src/features/watch/" + file, import.meta.url), "utf8");

test("315 live buttons, double click and rail use the workspace, standalone players retain DOM fullscreen", () => {
  const page = source("WatchPage.tsx");
  const player = source("Player.tsx");
  assert.match(page, /onFullscreen=\{toggleFullscreen\}/);
  assert.match(page, /workspaceFullscreen=\{\{ active: fullscreen, toggle: onFullscreen \}\}/);
  assert.match(page, /getState\(\)\.applyCellCount\(next.length\);\s+orderRef.current = next;/);
  assert.match(page, /const floatingRail = fullscreen && !showList/);
  assert.match(page, /floatingRail \? "right-12" : "right-0"/);
  assert.match(player, /workspaceFullscreen\?\.active \?\? domFullscreenActive/);
  assert.match(player, /if \(workspaceFullscreen\) \{\s+workspaceFullscreen.toggle\(\);\s+return;/);
  assert.match(player, /requestDocumentFullscreen\(shell\)/);
  assert.match(player, /onDoubleClick=\{\(\) => \{\s+window.clearTimeout\(clickTimer.current\);[\s\S]{0,380}fullscreen\(\)/);
  assert.doesNotMatch(page + player, /fullscreenTarget/);
});

test("315 the latest system event and in-app toggle win over late fullscreen reads", async () => {
  const old = Promise.withResolvers();
  const writes = [];
  const states = [];
  const win = {
    isFullscreen: () => old.promise,
    setFullscreen: async (value) => { writes.push(value); },
  };
  const control = createWorkspaceFullscreen(win, state => states.push(state), assert.fail);
  const firstRead = control.sync();
  await Promise.all([control.toggle(), control.toggle()]);
  old.resolve(false);
  await firstRead;
  assert.deepEqual(writes, [true]);
  assert.deepEqual(states, [true]);
  await control.sync();
  await control.sync();
  assert.deepEqual(states, [true, false]);
  await control.toggle();
  control.dispose();
  await control.toggle();
  assert.deepEqual(writes, [true, true, false]);
});

test("315 unmount during a pending entry restores the window without touching a newer page", async () => {
  const entry = Promise.withResolvers();
  const writes = [];
  const controller = createWorkspaceFullscreen({
    isFullscreen: async () => false,
    setFullscreen: async (value) => { writes.push(value); if (value) await entry.promise; },
  }, assert.fail, assert.fail);
  const toggle = controller.toggle();
  controller.dispose();
  entry.resolve();
  await toggle;
  assert.deepEqual(writes, [true, false]);
});

test("315 a fresh controller clears stale icons and failed fullscreen entry is retryable", async () => {
  const states = [];
  const errors = [];
  let calls = 0;
  const controller = createWorkspaceFullscreen({
    isFullscreen: async () => false,
    setFullscreen: async value => {
      if (++calls === 1) throw new Error("unavailable");
      assert.equal(value, true);
    },
  }, value => states.push(value), error => errors.push(error.message));
  await controller.sync();
  await controller.toggle();
  await controller.toggle();
  assert.deepEqual(states, [false, true]);
  assert.deepEqual(errors, ["unavailable"]);
});

test("315 playing events outrank starting snapshots during refresh and queued restore", () => {
  const views = createViewSnapshots();
  const before = views.begin();
  const queued = views.begin();
  const event = [{ roomId: "A", status: "playing" }];
  views.event(event);
  for (const resolve of [before, queued]) {
    assert.equal(resolve([{ roomId: "A", status: "starting" }]), event);
  }
  const slow = views.begin();
  const fast = views.begin();
  const replacement = [{ roomId: "B", status: "playing" }];
  assert.equal(fast(replacement), replacement);
  assert.equal(slow(event), replacement);
  const close = views.begin();
  views.event([]);
  assert.deepEqual(close(replacement), []);
});

test("315 room addition cannot start playback after leaving, including queued replacements", () => {
  const page = source("WatchPage.tsx");
  const action = page.slice(page.indexOf("async function watchRoom"), page.indexOf("async function closeSlot"));
  assert.match(action, /runViewTransition\(async \(\) => \{\s+if \(!mountedRef.current\) return;/);
  assert.match(action, /if \(!mountedRef.current\) return;\s+if \(session\) await viewReplace/);
  assert.match(action, /await load\(\);\s+if \(mountedRef.current && view.room.isLive\) await watchRoom/);
});

test("315 Escape can dismiss a portaled placement menu before its parent but not above another dialog", (t) => {
  const parent = {contains: () => false};
  const owner = {contains: () => false};
  const layers = [parent, owner];
  const previous = Object.getOwnPropertyDescriptor(globalThis, "document");
  Object.defineProperty(globalThis, "document", {configurable:true, value:{querySelectorAll:()=>layers}});
  t.after(() => {
    if (previous) Object.defineProperty(globalThis, "document", previous);
    else delete globalThis.document;
  });
  assert.equal(layerHandlesKey({}, parent), true);
  assert.equal(layerHandlesKey({}, owner, parent), false);
  layers.push({contains:()=>false});
  assert.equal(layerHandlesKey({}, owner, parent), true);
  assert.equal(layerHandlesKey({defaultPrevented:true}, owner, parent), true);
});

test("315 cancelling a pointer drag never commits the hovered swap", () => {
  const target = new EventTarget();
  const results = [];
  const release = listenForDrag(target, ()=>{}, commit => results.push(commit));
  target.dispatchEvent(new Event("pointercancel"));
  target.dispatchEvent(new Event("pointerup"));
  release();
  target.dispatchEvent(new Event("pointercancel"));
  assert.deepEqual(results, [false, true]);
});

test("315 resizing and adjusting outer dividers re-clamps nested columns without changing the saved ratios", () => {
  let tree = portraitTree(4);
  for (const path of ["bb","b",""]) tree = updateRatio(tree, path, 0.8);
  const saved = JSON.stringify(tree);
  for (const width of [1900, 1132, 1536, 1132]) {
    const {cells, dividers} = computeLayout(tree, width, 800, {pad:0,gap:0});
    assert.equal(cells.size, 4);
    assert.equal([...cells.values()].reduce((sum,r) => sum+r.width,0), width);
    for (const cell of cells.values()) assert.ok(cell.width >= MIN_CELL_WIDTH);
    for (const line of dividers) assert.ok(line.avail * (1-line.ratio) >= MIN_CELL_WIDTH - 1);
  }
  const regular = computeLayout(tree, 1132, 700);
  for (const cell of regular.cells.values()) assert.ok(cell.width - 2 >= 268);
  const preview = computeLayout(tree, 100, 64, {pad:0,gap:2.5,preview:true});
  assert.equal(preview.dividers.find(d => d.path === "").ratio, 0.8);
  assert.equal(JSON.stringify(tree), saved);
});

test("315 reading position follows the same row on resize and ignores programmatic scroll events", () => {
  const anchor = createReadingAnchor();
  const view = { scrollTop: 200, getBoundingClientRect: () => ({top:40}), contains:()=>true };
  let rowY = 190;
  const row = {getBoundingClientRect:()=>({top:40+rowY-view.scrollTop,bottom:75+rowY-view.scrollTop})};
  anchor.remember(view, {children:[{getBoundingClientRect:()=>({bottom:39})}, row]});
  rowY = 160;
  anchor.restore(view);
  assert.equal(view.scrollTop,170);
  assert.equal(anchor.isRestored(view),true);
  view.scrollTop -= 8;
  assert.equal(anchor.isRestored(view),false);
  anchor.reset();
  anchor.restore(view);
  assert.equal(view.scrollTop,162);
});
