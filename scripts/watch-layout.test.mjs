import assert from "node:assert/strict";
import test from "node:test";
import {
  applyRoomOpen,
  beginDragTrack,
  buildTree,
  clampRatio,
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
