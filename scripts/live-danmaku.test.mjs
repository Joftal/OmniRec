import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  HISTORY_LIMIT, atLatest, canShowDanmakuList, createLiveDanmaku,
} from "../src/features/watch/liveDanmaku.ts";
import { segmentsOf } from "../src/features/watch/danmakuSegments.ts";

const chat = (content) => ({ kind: "chat", content, user: null, emotes: [], offsetMs: 0 });
function connectedRoom() {
  const feed = createLiveDanmaku("a");
  let deliver;
  const cleanup = feed.connect(async (receive) => {
    deliver = receive;
    return () => {};
  });
  feed.setHistoryEnabled(true);
  return { feed, send: (messages, roomId = "a") => deliver({ roomId, messages }), cleanup };
}

test("only the matching single live tile can open chat, including during replacement", () => {
  const a = { roomId: "a" };
  const b = { roomId: "b" };
  assert.equal(canShowDanmakuList(["a"], [a]), true);
  for (const [order, slots] of [
    [[], []], [[null], [a]], [["a"], []], [["a"], [b]], [["a", null], [a]],
    [["a","b"], [a]], [["a","b"], [a,b]], [["a"], [a,b]],
  ]) assert.equal(canShowDanmakuList(order, slots), false);
});

test("one room feed shares batches without replaying old messages to the overlay", () => {
  const { feed, send, cleanup } = connectedRoom();
  const overlay = [];
  const off = feed.subscribe((incoming) => overlay.push(...incoming));
  const repeated = chat("666");
  send([chat("other")], "b");
  send([repeated, repeated]);
  off();
  const before = feed.getSnapshot();
  assert.equal(before.length, 2);
  assert.deepEqual(before.map(row => row.id), [1,2]);
  assert.match(before[0].time, /^\d{2}:\d{2}:\d{2}$/);
  assert.equal(before[0].time, before[1].time);
  let updates = 0;
  const closeList = feed.subscribe(() => updates++);
  send([]);
  send([chat("another room")], "b");
  assert.equal(feed.getSnapshot(), before);
  send([chat("list only")]);
  feed.subscribe((batch) => overlay.push(...batch));
  send([chat("both")]);
  closeList();
  send([chat("overlay only")]);
  cleanup();
  send([chat("late")]);
  assert.equal(updates, 2);
  assert.deepEqual(overlay.map(m => m.content), ["666", "666", "both", "overlay only"]);
  assert.equal(feed.getSnapshot().length, 5);
  assert.equal(before.length, 2);
});

test("reading snapshots stay still across eviction and bursts, and multi-view drops history", () => {
  const { feed, send } = connectedRoom();
  const burst = (length) => Array.from({length}, (_,i) => chat(String(i)));
  send(burst(HISTORY_LIMIT));
  const reading = feed.getSnapshot();
  send(burst(6));
  assert.equal(feed.getSnapshot().length, HISTORY_LIMIT);
  assert.equal(feed.getSnapshot()[0], reading[6]);
  send(burst(5 * HISTORY_LIMIT));
  const latest = feed.getSnapshot();
  assert.equal(latest.length, HISTORY_LIMIT);
  assert.equal(latest.at(-1).id - reading.at(-1).id, 6 + 5 * HISTORY_LIMIT);
  assert.equal(latest[0].message.content, String(4 * HISTORY_LIMIT));
  assert.equal(reading[0].id, 1);
  feed.setHistoryEnabled(false);
  let received;
  feed.subscribe((batch) => { received = batch; });
  const next = [chat("multi")];
  send(next);
  assert.equal(received, next);
  feed.setHistoryEnabled(true);
  assert.deepEqual(feed.getSnapshot(), []);
  send([chat("single")]);
  assert.deepEqual(feed.getSnapshot().map(row => row.message.content), ["single"]);
});

test("late async unlisten on unmount cannot feed the next session", async () => {
  let finish;
  let sends;
  let stops = 0;
  const feed = createLiveDanmaku("a");
  feed.setHistoryEnabled(true);
  const cleanup = feed.connect((receive) => {
    sends = receive;
    return new Promise(resolve => { finish = resolve; });
  });
  cleanup();
  sends({ roomId:"a", messages: [chat("late")] });
  finish(() => stops++);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(stops, 1);
  assert.deepEqual(feed.getSnapshot(), []);
});

test("returning to latest allows fractional pixels and elastic overscroll", () => {
  const at = scrollTop => atLatest({ scrollTop, scrollHeight: 1300, clientHeight: 300 });
  assert.equal(at(1001), true);
  assert.equal(at(999.25), true);
  assert.equal(at(978), false);
  assert.equal(at(-4), false);
  assert.equal(atLatest({scrollHeight:300, clientHeight:300, scrollTop:0}), true);
});

test("chat, emotes and paid messages use the same normalized content in both layouts", () => {
  const read = name => readFileSync(new URL("../src/features/watch/" + name, import.meta.url), "utf8");
  const list = read("DanmakuList.tsx");
  const page = read("WatchPage.tsx");
  const emote = { alt:"笑", url:"https://i0.hdslb.com/a.png" };
  const message = { ...chat("前[笑]后"), user:"ignored", emotes:[emote] };
  assert.deepEqual(segmentsOf(message), [
    {kind:"text",text:"前"},{kind:"emote",emote},{kind:"text",text:"后"},
  ]);
  for (const kind of ["gift","super_chat","guard"]) {
    const segments = segmentsOf({...chat("正文"), user:"昵称", kind});
    assert.deepEqual(segments.map(item=>item.text), ["昵称：","正文"]);
  }
  assert.match(list, /segmentsOf\(message\)/);
  assert.match(list, /usePlatformImage\("bilibili", emote.url\)/);
  assert.doesNotMatch(list, /src=\{emote.url\}|dangerouslySetInnerHTML|localStorage|onDanmakuBatch/);
  assert.match(page, /const showList = single && danmakuList/);
  assert.match(page, /<Player\s+key=\{sourceKey\}/);
  assert.match(page, /<DanmakuCanvas live=\{live\} enabled=\{showOverlay\}/);
  assert.match(page, /<DanmakuList\s+live=\{live\}/);
});

test("standalone player recognizes its own DOM fullscreen container only", async () => {
  const { isInsideDocumentFullscreen } = await import("../src/lib/fullscreenCompat.ts");
  const video = { contains: candidate => candidate === video };
  const cell = { contains: candidate => candidate === video || candidate === cell };
  assert.equal(isInsideDocumentFullscreen(video, {fullscreenElement:video}), true);
  assert.equal(isInsideDocumentFullscreen(video, {webkitFullscreenElement:cell}), true);
  assert.equal(isInsideDocumentFullscreen({}, {fullscreenElement:cell}), false);
  assert.equal(isInsideDocumentFullscreen(video, {}), false);
  assert.equal(isInsideDocumentFullscreen(null, {fullscreenElement:cell}), false);
});

test("automatic chat follow and hover stay quiet while manual scrolling can reveal the thumb", () => {
  const read = file => readFileSync(new URL("../src/" + file, import.meta.url), "utf8");
  const list = read("features/watch/DanmakuList.tsx");
  const area = read("components/arc/scroll-area/scroll-area.tsx");
  const css = read("components/arc/scroll-area/scroll-area.module.css");
  assert.match(list, /scrollbars=\{\(node\) => !atLatest\(node\) && !anchor\.isRestored\(node\)\}/);
  assert.match(area, /if \(typeof scrollbars !== "function" \|\| scrollbars\(event.currentTarget\)\) wake\(\)/);
  assert.match(css, /\.root\[data-scrollbars="auto"\]:hover > \.track/);
  assert.doesNotMatch(css, /\.root:hover > \.track/);
  assert.match(css, /\.root\[data-scrolling\] > \.track/);
});

test("watch starts compact and restores an explicit opt-out independently of the chat panel", async (t) => {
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
  const fresh = async name => (await import("../src/lib/watchPrefs.ts?" + name)).useWatchPrefs.getState();
  const first = await fresh("first");
  assert.equal(first.compact, true);
  assert.equal(first.danmakuList, false);
  first.setCompact(false);
  first.setDanmakuList(true);
  const restored = await fresh("restored");
  assert.equal(restored.compact, false);
  assert.equal(restored.danmakuList, true);
  // 关到零格、单路替换及重启都保留开关。恢复带占位的分屏也会清掉。
  for (const count of [0, 1, 1]) restored.applyCellCount(count);
  const single = await fresh("single");
  assert.equal(single.danmakuList, true);
  for (const count of [2, 3, 4]) {
    single.setDanmakuList(true);
    single.applyCellCount(count);
    single.applyCellCount(1);
    const back = await fresh("back-" + count);
    assert.equal(back.danmakuList, false);
    assert.equal(back.compact, false);
  }
  memory.set("omnirec.watch", JSON.stringify({state: {compact: false}, version: 0}));
  const old = await fresh("legacy");
  assert.equal(old.compact, false);
  assert.equal(old.danmakuList, false);
});

test("A → B → A and same-room reentry discard the old batch even through the new listener", async () => {
  const sessions = [["A", "1"], ["B", "2"], ["A", "3"], ["A", "4"]];
  let stops = 0;
  const deliveries = [];
  for (const [roomId, generation] of sessions) {
    const feed = createLiveDanmaku(roomId, generation);
    feed.setHistoryEnabled(true);
    const overlay = [];
    const off = feed.subscribe(messages => overlay.push(...messages));
    const disconnect = feed.connect(async handler => {
      deliveries.push(handler);
      return () => { stops++; };
    });
    await Promise.resolve();
    for (const send of deliveries) {
      for (const [room, viewGeneration] of [...sessions, [roomId, null], [roomId, undefined], ["other", generation]]) {
        send({ roomId: room, viewGeneration, messages: [chat(room + viewGeneration)] });
      }
    }
    assert.deepEqual(feed.getSnapshot().map(row => row.message.content), [roomId + generation]);
    assert.deepEqual(overlay.map(row => row.content), [roomId + generation]);
    disconnect();
    disconnect();
    deliveries.at(-1)({ roomId, viewGeneration: generation, messages: [chat("after close")] });
    assert.equal(overlay.length, 1);
    off();
    feed.setHistoryEnabled(false);
    assert.equal(feed.getSnapshot().length, 0);
  }
  assert.equal(stops, sessions.length);
});
