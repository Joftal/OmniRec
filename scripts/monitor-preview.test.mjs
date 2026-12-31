import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { roomPreview } from "../src/features/monitor/roomStatus.ts";
import { rowOffsets, rowWindow, ROW_H } from "../src/components/ui/rowWindow.ts";

test("historical covers and avatar URLs are never selected offline or while unconfirmed", () => {
  for (const platform of ["bilibili", "douyu", "douyin", "huya", "soop"]) {
    const room = { platform, lastCheckedAt: 123, isLive: false, coverUrl: "old.jpg", avatarUrl: "animated.gif" };
    assert.equal(roomPreview({ room }), "offline");
    assert.equal(roomPreview({ room, error: "failed" }), "unknown");
    assert.equal(roomPreview({ room: { ...room, lastCheckedAt: null } }), "unknown");
    assert.equal(roomPreview({ room, recording: {} }), "unknown");
    const live = { ...room, isLive: true };
    assert.equal(roomPreview({ room: live, recording: {} }), "cover");
    assert.equal(roomPreview({ room: { ...live, coverUrl: "" } }), "unknown");
    assert.equal(roomPreview({ room }), "offline");
  }
});

test("both approved offline themes are external, static and self-contained", () => {
  const css = readFileSync("src/styles/index.css", "utf8");
  for (const theme of ["light", "dark"]) {
    const name = "offline-" + theme + ".svg";
    assert.ok(css.includes(name));
    const svg = readFileSync("src/assets/" + name, "utf8");
    assert.match(svg, /viewBox="0 0 640 360"/);
    assert.doesNotMatch(svg, /<(?:animate|script|image|foreignObject)|(?:href|src)="(?!#)/i);
  }
});

test("large lists bound mounted rows and retain focused edits across jumps and measured height changes", () => {
  const ids = Array.from({length: 1000}, (_, i) => String(i));
  const heights = new Map([["0", 300], ["900", 200]]);
  const offsets = rowOffsets(ids, heights);
  assert.equal(offsets.at(-1), 998 * ROW_H + 500);
  assert.deepEqual(rowWindow([0], 0, 800, -1), []);
  for (const top of [0, 95, 220, 279, 300, 3222, 65432, offsets.at(-1) - 800]) {
    const indices = rowWindow(offsets, top, 800, 123);
    assert.ok(indices.length <= 21 && indices.includes(123));
    for (let i = 0; i < ids.length; ++i) {
      if (offsets[i] < top + 800 && offsets[i+1] > top) assert.ok(indices.includes(i));
    }
  }
  assert.deepEqual(rowOffsets(["900", "0"], heights), [0, 200, 500]);
  assert.deepEqual(rowWindow([0, 76], 80000, 800, -1), [0]);
});

test("avatar, row and detail requests stay distinct, deduplicated and on loopback even with the proxy off", async t => {
  const { createServer } = await import("vite");
  const calls = [];
  let receive, onError;
  globalThis.document = { addEventListener(type, fn) { if (type === "error") onError = fn; } };
  globalThis.previewTest = {
    subscribe(callback) {
      receive = callback;
      receive({ enabled: false });
    },
    invoke: async (cmd, { kind, items }) => {
      assert.equal(cmd, "proxy_images");
      calls.push({ kind, items });
      return items.map((_, i) => "http://127.0.0.1:8080/i/local/" + kind + calls.length + "-" + i);
    },
  };
  const server = await createServer({
    configFile: false, appType: "custom",
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
    plugins: [{ name: "test-preview-ipc", load(id) {
      if (id.endsWith("/lib/invoke.ts")) return "export const invoke = globalThis.previewTest.invoke";
      if (id.endsWith("/lib/proxy.ts")) return "export const subscribeProxy = globalThis.previewTest.subscribe";
    }}],
  });
  t.after(async () => { delete globalThis.document; delete globalThis.previewTest; await server.close(); });
  const { platformImage, rememberMonitorImage, retainMonitorFrames, monitorFrame } = await server.ssrLoadModule("/src/lib/platformImage.ts");
  t.mock.timers.enable({ apis: ["Date"], now: Date.now() });
  const drawn = [];
  document.createElement = tag => {
    assert.equal(tag, "canvas");
    return { getContext: () => ({ drawImage: img => drawn.push(img.currentSrc) }) };
  };
  let leave = retainMonitorFrames();
  const capture = (...urls) => urls.forEach(currentSrc =>
    rememberMonitorImage({ currentSrc, complete: true, naturalWidth: 96, naturalHeight: 96 }));
  const url = "https://profile.img.sooplive.com/avatar.jpg";
  const request = kind => platformImage("soop", url, kind);
  assert.equal(await request("original"), url);
  const [avatar, same, cover, detail] = await Promise.all(["avatar", "avatar", "cover", "detail"].map(request));
  assert.equal(avatar, same);
  assert.equal(new Set([avatar, cover, detail]).size, 3);
  assert.ok([avatar, cover, detail].every(src => src.startsWith("http://127.0.0.1:")));
  assert.deepEqual(calls.map(c => c.kind), ["avatar", "cover", "detail"]);
  assert.ok(calls.every(c => c.items.length === 1 && c.items[0][0] === "soop"));
  const frame = kind => monitorFrame("soop", url, kind);
  rememberMonitorImage({ currentSrc: avatar, complete: false, naturalWidth: 96, naturalHeight: 96 });
  rememberMonitorImage({ currentSrc: avatar, complete: true, naturalWidth: 0, naturalHeight: 0 });
  assert.equal(frame("avatar"), undefined);
  capture(url, avatar, avatar, cover, detail);
  assert.deepEqual(drawn, [avatar, cover]);
  assert.ok(frame("avatar") && frame("cover"));
  assert.equal(frame("detail"), undefined);
  assert.equal(monitorFrame("bilibili", url, "avatar"), undefined);
  assert.equal(monitorFrame("soop", url + "?v=2", "avatar"), undefined);
  leave();
  leave = retainMonitorFrames();
  leave();
  assert.ok(frame("avatar"), "a rapid tab switch keeps the previous frame");
  assert.equal(calls.length, 3, "preview never requests another image");
  onError({ target: { tagName: "IMG", src: avatar } });
  assert.equal(frame("avatar"), undefined);
  assert.ok(frame("cover"));
  assert.equal(await request("avatar"), "");
  assert.equal(await request("cover"), cover);
  assert.equal(calls.length, 3);
  t.mock.timers.tick(29_999);
  assert.ok(frame("cover"));
  t.mock.timers.tick(1);
  assert.equal(frame("cover"), undefined);
  t.mock.timers.tick(29_999);
  assert.equal(await request("avatar"), "");
  assert.equal(calls.length, 3);
  t.mock.timers.tick(1);
  const recovered = await request("avatar");
  assert.ok(recovered && recovered !== avatar);
  assert.equal(calls.length, 4);
  t.mock.timers.tick(209_999);
  leave = retainMonitorFrames();
  capture(cover);
  assert.ok(frame("cover"));
  t.mock.timers.tick(1);
  assert.equal(frame("cover"), undefined);
  assert.notEqual(await request("cover"), cover);
  assert.equal(await request("avatar"), recovered);
  capture(recovered);
  assert.ok(frame("avatar"));
  receive({ enabled: true, configRevision: 2 });
  assert.equal(frame("avatar"), undefined);
  capture(recovered);
  assert.equal(frame("avatar"), undefined);
  const renewed = await request("avatar");
  assert.ok(renewed && renewed !== recovered && renewed !== url);
  assert.notEqual(await request("original"), url);
  assert.equal(calls.at(-1).kind, "original");
  const before = calls.length;
  for (let i = 0; i < 3; i++) {
    const src = await request("original");
    assert.ok(src);
    onError({ target: { tagName: "IMG", src } });
  }
  assert.equal(await request("original"), "");
  assert.equal(calls.length - before, 2);
  receive({ enabled: true, configRevision: 3 });
  assert.ok(await request("original"));
  const sources = [["bilibili", "i0.hdslb.com"], ["douyin", "p3.douyinpic.com"],
    ["huya", "huyaimg.msstatic.com"], ["douyu", "apic.douyucdn.cn"], ["soop", "profile.img.sooplive.com"]];
  const firstChunk = calls.length;
  const previews = Array.from({length: 1000}, (_, i) => {
    const [platform, host] = sources[i % sources.length];
    const address = `https://${host}/${i}.jpg`;
    return Promise.all([platformImage(platform, address, "avatar"), platformImage(platform, address, "avatar")]);
  });
  const pairs = await Promise.all(previews);
  assert.ok(pairs.every(([one, two]) => one && one === two));
  assert.deepEqual(calls.slice(firstChunk).map(c => c.items.length), [200,200,200,200,200]);
  assert.equal(new Set(pairs.map(([one]) => one)).size, 1000);
  drawn.length = 0;
  capture(...pairs.map(([one]) => one));
  assert.equal(drawn.length, 1000);
  const held = pairs.filter((_, i) => {
    const [platform, host] = sources[i % 5];
    return monitorFrame(platform, `https://${host}/${i}.jpg`, "avatar");
  });
  assert.equal(held.length, 48);
  leave();
  receive({ enabled: false });
});

test("an offscreen editor saves during blur before the row loses its pin", () => {
  const source = readFileSync("src/components/ui/VirtualRows.tsx", "utf8");
  assert.match(source, /onBlur=\{event => \{[^}]*setPinned\(undefined\)/);
  assert.doesNotMatch(source, /onBlurCapture/);
});

test("mixed 5000-room events publish once and preserve newer snapshot membership", async t => {
  const { RoomViewSync } = await import("../src/features/monitor/roomViewPatch.ts");
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const sync = new RoomViewSync();
  const platforms = ["bilibili", "huya", "douyu", "douyin", "soop"];
  const rooms = Array.from({length: 5000}, (_, i) =>
    ({ room: { id: String(i), platform: platforms[i % 5], isLive: false } }));
  await sync.refresh(async () => rooms);
  const published = [];
  const publish = rows => published.push(rows);
  for (const {room} of rooms) {
    assert.ok(sync.enqueue({room: {...room, isLive: true}}, publish));
  }
  sync.enqueue(rooms[35], publish);
  t.mock.timers.tick(31);
  assert.equal(published.length, 0);
  t.mock.timers.tick(1);
  assert.equal(published.length, 1);
  assert.equal(published[0].filter(v => v.room.isLive).length, 4999);
  assert.equal(published[0][35], rooms[35]);
  assert.ok(rooms.every(v => !v.room.isLive));
  const delayed = Promise.withResolvers();
  sync.enqueue({room: {...rooms[1].room, title: "before"}}, publish);
  const pending = sync.refresh(() => delayed.promise);
  sync.enqueue({room: {...rooms[2].room, title: "during"}}, publish);
  sync.enqueue(rooms[0], publish);
  delayed.resolve(rooms.slice(1));
  await pending;
  t.mock.timers.tick(32);
  assert.equal(published[1].length, 4999);
  assert.equal(published[1][0].room.title, undefined);
  assert.equal(published[1][1].room.title, "during");
  assert.equal(sync.enqueue(rooms[0], publish), false);
  sync.enqueue(rooms[1], publish);
  sync.dispose();
  t.mock.timers.tick(32);
  assert.equal(published.length, 2);
});

test("long follow, watch and removed lists use measured rows smaller than the monitor row", () => {
  const ids = Array.from({length: 10000}, (_, i) => String(i));
  for (const estimate of [52,54,60]) {
    const offsets = rowOffsets(ids, new Map([["0", 44], ["9998", 113]]), estimate);
    assert.equal(offsets.at(-1), 9998 * estimate + 157);
    for (const top of [0, 134, 10100, offsets.at(-1) - 445]) {
      const indices = rowWindow(offsets, top, 445, 42);
      assert.ok(indices.length < 21 && indices.includes(42));
      for (let i = 0; i < ids.length; i++) {
        if (offsets[i] < top + 445 && offsets[i+1] > top) assert.ok(indices.includes(i));
      }
    }
  }
});
