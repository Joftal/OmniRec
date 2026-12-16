import assert from "node:assert/strict";
import test from "node:test";
import {
  MIN_CELL_WIDTH,
  applyRoomOpen,
  beginDragTrack,
  buildTree,
  clampRatio,
  computeLayout,
  countAxisLeaves,
  layoutVariant,
  moveDragTrack,
  parseLayout,
  portraitTree,
  resolveDragSwap,
  updateRatio,
} from "../src/features/watch/split.ts";
import { startWatchMountSync } from "../src/features/watch/watchMount.ts";

test("restored layouts use the saved split directions even after resizing", () => {
  for (const [tree, count, variant] of [
    [buildTree(2, "alt"), 2, "alt"],
    [buildTree(3, "alt"), 3, "alt"],
    [portraitTree(3), 3, "portrait"],
    [portraitTree(4), 4, "portrait"],
  ]) {
    const rooms = ["B", "A", "C", "D"].slice(0, count);
    const resized = updateRatio(tree, "", 0.38);
    const restored = parseLayout(JSON.stringify({ version: 1, count, tree: resized, rooms }));
    assert.ok(restored);
    assert.deepEqual(restored.rooms, rooms);
    assert.deepEqual(restored.tree, resized);
    assert.equal(layoutVariant(restored.tree), variant);
  }
});

test("default trees after adding or removing a slot use the default selection", () => {
  for (const count of [1, 2, 3, 4]) {
    assert.equal(layoutVariant(buildTree(count)), "default");
  }
});

test("open completions preserve earlier opens, closes and reordered replacement targets", () => {
  let rooms = applyRoomOpen(["A"], "B", undefined, -1);
  rooms = applyRoomOpen(rooms, "C", undefined, -1);
  assert.deepEqual(rooms, ["A", "B", "C"]);
  rooms = rooms.filter((id) => id !== "A");
  assert.deepEqual(applyRoomOpen(rooms, "D", "C", 2), ["B", "D"]);
  assert.deepEqual(applyRoomOpen(rooms, "B", undefined, -1), rooms);
});

test("parseLayout rejects non-integer counts/indices, duplicate rooms, and null ghost slots", () => {
  const two = buildTree(2);
  assert.equal(parseLayout(JSON.stringify({ version: 1, count: 1.5, tree: buildTree(1), rooms: ["A"] })), null);
  assert.equal(
    parseLayout(JSON.stringify({ version: 1, count: 1, tree: { kind: "leaf", index: 0.5 }, rooms: ["A"] })),
    null,
  );
  assert.equal(parseLayout(JSON.stringify({ version: 1, count: 2, tree: two, rooms: ["A", "A"] })), null);
  assert.equal(parseLayout(JSON.stringify({ version: 1, count: 2, tree: two, rooms: ["A", null] })), null);
  assert.equal(parseLayout(JSON.stringify({ version: 1, count: 2, tree: two, rooms: ["A", ""] })), null);
  assert.equal(parseLayout(JSON.stringify({ version: 1, count: 2, tree: two, rooms: ["A"] })), null);
  const empty = parseLayout(JSON.stringify({ version: 1, count: 0, tree: buildTree(1), rooms: [] }));
  assert.deepEqual(empty?.rooms, []);
});

test("slow multi-step split drag accumulates displacement from pointerdown and swaps", () => {
  let drag = beginDragTrack(200, 120);
  for (let step = 1; step <= 10; step += 1) {
    drag = moveDragTrack(drag, 200 + step * 2, 120);
    if (step <= 2) assert.equal(drag.moved, false);
  }
  assert.equal(drag.startX, 200);
  assert.equal(drag.startY, 120);
  assert.equal(drag.x, 220);
  assert.equal(drag.moved, true);
  assert.equal(resolveDragSwap(0, 1, drag.moved), 1);
  assert.equal(resolveDragSwap(0, 0, drag.moved), null);
  assert.equal(resolveDragSwap(0, 1, false), null);
  assert.equal(resolveDragSwap(0, null, drag.moved), null);
});

test("watch mount subscribes before snapshot fetch and reconciles view events", async () => {
  const events = [];
  let resolveSubscription = null;
  let emitView = null;
  let fetchCount = 0;
  let readyResult = null;
  const mount = startWatchMountSync({
    subscribeViews: (handler) => {
      events.push("subscribe");
      emitView = handler;
      return new Promise((resolve) => {
        resolveSubscription = () =>
          resolve(() => {
            events.push("unlisten");
          });
      });
    },
    fetchSnapshot: async () => {
      fetchCount += 1;
      events.push(`fetch:${fetchCount}`);
      if (fetchCount === 1) {
        // 快照拉取期间流快速起播：视图事件先到，快照已过期。
        emitView([{ slot: 0, roomId: "fast" }]);
        return {
          rawLayout: "",
          rooms: [{ room: { id: "fast" } }],
          slots: [{ slot: 0, roomId: "starting" }],
        };
      }
      return {
        rawLayout: "",
        rooms: [{ room: { id: "fast" } }],
        slots: [{ slot: 0, roomId: "fast" }],
      };
    },
    isSeedActive: () => false,
    onViewEvent: (slots) => events.push(`event:${slots[0].roomId}`),
    onReady: (snapshot, meta) => {
      events.push("ready");
      readyResult = { snapshot, meta };
    },
  });

  assert.deepEqual(events, ["subscribe"]);
  assert.equal(fetchCount, 0);
  resolveSubscription();
  await mount.ready;
  assert.ok(events.indexOf("subscribe") < events.indexOf("fetch:1"));
  assert.equal(fetchCount, 2);
  assert.ok(events.includes("event:fast"));
  assert.equal(readyResult.meta.slotsFresh, true);
  assert.equal(readyResult.meta.seedActive, false);
  assert.equal(readyResult.snapshot.slots[0].roomId, "fast");
  mount.dispose();
});

test("watch mount exposes newest event slots when every snapshot races a view event", async () => {
  let emitView = null;
  let fetchCount = 0;
  let ready = null;
  const mount = startWatchMountSync({
    subscribeViews: (handler) => {
      emitView = handler;
      return Promise.resolve(() => undefined);
    },
    fetchSnapshot: async () => {
      fetchCount += 1;
      emitView([{ slot: 0, roomId: `event-${fetchCount}` }]);
      return {
        rawLayout: "",
        rooms: [],
        slots: [{ slot: 0, roomId: `stale-${fetchCount}` }],
      };
    },
    isSeedActive: () => false,
    onViewEvent: () => undefined,
    onReady: (snapshot, meta) => {
      ready = { snapshot, meta };
    },
  });
  await mount.ready;
  assert.equal(fetchCount, 3);
  assert.equal(ready.meta.slotsFresh, false);
  assert.equal(ready.meta.seedActive, false);
  assert.equal(ready.meta.latestEventSlots?.[0]?.roomId, "event-3");
  assert.equal(ready.snapshot.slots[0].roomId, "stale-3");
  mount.dispose();
});

test("watch mount snapshot cannot overwrite an active monitor seed", async () => {
  const applied = [];
  let seedActive = false;
  let releaseSnapshot = null;
  const snapshotPromise = new Promise((resolve) => {
    releaseSnapshot = resolve;
  });
  const mount = startWatchMountSync({
    subscribeViews: async () => () => undefined,
    fetchSnapshot: () => {
      seedActive = true;
      return snapshotPromise;
    },
    isSeedActive: () => seedActive,
    onViewEvent: () => undefined,
    onReady: (snapshot, meta) => {
      applied.push({ snapshot, meta });
    },
  });
  releaseSnapshot({
    rawLayout: JSON.stringify({
      version: 1,
      count: 1,
      tree: { kind: "leaf", index: 0 },
      rooms: ["old"],
    }),
    rooms: [],
    slots: [{ slot: 0, roomId: "stale" }],
  });
  await mount.ready;
  assert.equal(applied.length, 1);
  assert.equal(applied[0].meta.seedActive, true);
  assert.equal(applied[0].meta.slotsFresh, false);
  assert.equal(applied[0].snapshot.slots[0].roomId, "stale");
  assert.equal(applied[0].meta.slotsFresh && !applied[0].meta.seedActive, false);
  mount.dispose();
});

test("clampRatio centers at 0.5 when container is narrower than min bounds", () => {
  assert.equal(clampRatio(0.9, "row", 300), 0.5);
  assert.equal(clampRatio(0.1, "col", 200), 0.5);
  const normal = clampRatio(0.9, "row", 1200);
  assert.ok(normal > 0.5 && normal < 0.9);
});

test("F-55 portrait 3/4-column clampRatio reserves every leaf column in each subtree", () => {
  const three = portraitTree(3);
  assert.equal(countAxisLeaves(three, "row"), 3);
  const layout3 = computeLayout(three, 1000, 700);
  const root3 = layout3.dividers.find((divider) => divider.path === "");
  assert.ok(root3);
  assert.equal(root3.aLeaves, 1);
  assert.equal(root3.bLeaves, 2);
  const ratio3 = clampRatio(0.9, "row", root3.avail, root3.aLeaves, root3.bLeaves);
  assert.ok(Number.isFinite(ratio3));
  assert.ok(ratio3 <= 1 - (2 * MIN_CELL_WIDTH) / root3.avail + 1e-9);
  const cells3 = computeLayout(updateRatio(three, "", ratio3), 1000, 700).cells;
  for (const index of [1, 2]) {
    assert.ok(cells3.get(index).width >= MIN_CELL_WIDTH - 1, `right cell ${index} too narrow: ${cells3.get(index).width}`);
  }

  const four = portraitTree(4);
  assert.equal(countAxisLeaves(four, "row"), 4);
  const layout4 = computeLayout(four, 1400, 800);
  const root4 = layout4.dividers.find((divider) => divider.path === "");
  assert.ok(root4);
  assert.equal(root4.aLeaves, 1);
  assert.equal(root4.bLeaves, 3);
  const ratio4 = clampRatio(0.9, "row", root4.avail, root4.aLeaves, root4.bLeaves);
  assert.ok(Number.isFinite(ratio4));
  assert.ok(ratio4 <= 1 - (3 * MIN_CELL_WIDTH) / root4.avail + 1e-9);
  const cells4 = computeLayout(updateRatio(four, "", ratio4), 1400, 800).cells;
  for (const index of [1, 2, 3]) {
    assert.ok(cells4.get(index).width >= MIN_CELL_WIDTH - 1, `right cell ${index} too narrow: ${cells4.get(index).width}`);
  }

  // 极窄容器放不下所有最小宽时按叶数比例优雅降级，不产生 NaN 或倒置区间。
  const narrow = clampRatio(0.9, "row", 500, 1, 3);
  assert.ok(Number.isFinite(narrow));
  assert.equal(narrow, 0.25);
  const invalid = clampRatio(Number.NaN, "row", 0, 1, 2);
  assert.ok(Number.isFinite(invalid));
  assert.ok(invalid > 0 && invalid < 1);
  assert.equal(clampRatio(0.9, "row", 1000000, 1, 1) <= 0.8, true);
});
