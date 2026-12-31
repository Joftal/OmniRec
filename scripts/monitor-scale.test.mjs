import test from "node:test";
import assert from "node:assert/strict";
import { MonitorPreviewCache, roomListIndex } from "../src/features/monitor/roomListIndex.ts";
import { RoomViewSync } from "../src/features/monitor/roomViewPatch.ts";
import { roomPreview } from "../src/features/monitor/roomStatus.ts";
import { applyThumbnails } from "../src/features/media/thumbnailBatch.ts";
import { rowOffsets, rowWindow } from "../src/components/ui/rowWindow.ts";

const platforms = ["bilibili", "douyu", "huya", "douyin", "soop"];
const criteria = {
  query: "", tag: "all", platform: "all", onlyRecording: false,
  sort: { key: "live", dir: "asc" },
  collator: new Intl.Collator("zh-CN", { numeric: true }),
  platformText: key => key,
};
const sample = (n, livePercent) => Array.from({ length: n }, (_, i) => ({
  room: {
    id: String(i), platform: platforms[i % 5], hostName: "Room" + (i * 73 % n),
    title: "title" + i, roomKey: String(i), areaName: "test", tags: i % 2 ? "A,a,B" : "C",
    isLive: Math.floor(i / 5) % 100 < livePercent, lastCheckedAt: 1,
    avatarUrl: "avatar.gif", coverUrl: "cover.jpg",
  },
}));

test("monitor preview is bounded, local-only, language-specific and expires at 30 seconds", t => {
  t.mock.timers.enable({ apis: ["Date"], now: 10_000 });
  const cache = new MonitorPreviewCache();
  const views = sample(10000, 50);
  views[0].recording = {};
  const index = roomListIndex(views, { ...criteria, query: "no match" });
  cache.remember(index, "zh-CN");
  assert.equal(cache.read("en-US"), undefined);
  t.mock.timers.tick(29_999);
  const { rows, total, recording } = cache.read("zh-CN");
  assert.equal(total, 10000);
  assert.equal(recording, 1);
  assert.deepEqual(rows.map(v => v.room.hostName), Array.from({ length: 24 }, (_, i) => "Room" + i));
  assert.ok(rows.every(v => !v.room.avatarUrl && !v.room.coverUrl));
  assert.equal(views[0].room.avatarUrl, "avatar.gif");
  t.mock.timers.tick(1);
  assert.equal(cache.read("zh-CN"), undefined);
  cache.remember(index, "zh-CN", (platform, url, kind) =>
    platform === "soop" && url === "avatar.gif" && kind === "avatar");
  const cached = cache.read("zh-CN").rows;
  assert.ok(cached.some(v => v.room.avatarUrl));
  assert.ok(cached.every(v => !v.room.coverUrl && !!v.room.avatarUrl === (v.room.platform === "soop")));
  cache.remember(roomListIndex([], criteria), "zh-CN");
  assert.equal(cache.read("zh-CN"), undefined);
});

for (const n of [1000, 5000, 10000]) {
  test(n + " rooms: all offline, 10%, 50%, 100% live and back, across all platforms", () => {
    let index;
    for (const percent of [0, 10, 50, 100, 0]) {
      const views = sample(n, percent);
      index = roomListIndex(views, criteria, index);
      assert.equal(index.shown.length, n);
      assert.equal(index.counts.all, n);
      for (const key of platforms) {
        assert.equal(index.counts[key], n / 5);
        assert.equal(views.filter(v => v.room.platform === key && roomPreview(v) === "cover").length,
          n / 5 * percent / 100);
      }
      assert.equal(views.filter(v => roomPreview(v) === "offline").length, n * (100 - percent) / 100);
      assert.deepEqual(index.tagOptions.map(t => [t.value, t.count]), [["A", n/2], ["B", n/2], ["C", n/2]]);
      for (let rank = 0; rank < n; rank++) {
        assert.equal(views[index.shown[rank]].room.isLive, rank < n * percent / 100);
      }
      const offsets = rowOffsets(index.shown.map(i => index.keys[i]), new Map());
      for (const pos of [0, offsets[n] / 2, offsets[n] - 720]) {
        const window = rowWindow(offsets, pos, 720, -1);
        assert.ok(window.length > 0 && window.length <= 20);
      }
      const updated = views.slice();
      for (let i = 0; i < n; i += 17) {
        updated[i] = { room: { ...views[i].room, lastCheckedAt: 2, online: i } };
      }
      const next = roomListIndex(updated, criteria, index);
      for (const field of ["keys", "counts", "tagOptions", "shown"]) assert.equal(next[field], index[field]);
      assert.equal(next.views[17].room.online, 17);
    }
  });
}

test("incremental ordering, membership, tags, language and search match a fresh index after every change", () => {
  let state = 123;
  const pick = n => (state = (Math.imul(state, 1664525) + 1013904223) >>> 0) % n;
  let views = sample(80, 50), options = criteria;
  let prev = roomListIndex([], options);
  for (let turn = 0; turn < 500; turn++) {
    views = views.slice();
    const i = pick(views.length), v = views[i], r = v.room;
    switch (pick(16)) {
      case 0: views.reverse(); break;
      case 1: options = { ...options, query: ["", " TITLE ", "直播", "soop", "aaa"][pick(5)] }; break;
      case 2: options = { ...options, tag: ["all","B","C"][pick(3)] }; break;
      case 3: options = { ...options, sort: [null, {key:"live",dir:"desc"}, {key:"record",dir:"asc"}][pick(3)] }; break;
      case 4: options = { ...options, onlyRecording: !options.onlyRecording }; break;
      case 5: options = { ...options, platform: ["all", ...platforms][pick(6)] }; break;
      case 6: options = { ...options, collator: new Intl.Collator("en"), platformText: key => key + "直播" }; break;
      case 7: views[i] = { ...v, recording: v.recording ? null : {} }; break;
      case 8: views[i] = { ...v, titleMissing: !v.titleMissing }; break;
      case 9: views[i] = { ...v, room: { ...r, isLive: !r.isLive } }; break;
      case 10: views[i] = { ...v, room: { ...r, platform: platforms[pick(5)] } }; break;
      case 11: views[i] = { ...v, room: { ...r, id: "new" + turn } }; break;
      default: {
        const field = ["title","tags","note","hostName","areaName","roomKey","canonicalUrl"][pick(7)];
        views[i] = { ...v, room: { ...r, [field]: ["", "aaa", "B,C", "直播"][pick(4)] } };
      }
    }
    prev = roomListIndex(views, options, prev);
    assert.deepEqual(prev, roomListIndex(views, options));
    // Keep filters from hiding every row through the rest of the sequence.
    if (turn % 12 === 11) options = criteria;
  }
  assert.deepEqual(roomListIndex([], criteria, prev), roomListIndex([], criteria));
});

test("hidden window coalesces 30000 events, cancels pre-hide publication and resumes once", t => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const sync = new RoomViewSync();
  const views = sample(10000, 0);
  sync.current = views;
  const publications = [];
  const publish = rows => publications.push(rows);
  sync.enqueue(views[1], publish);
  sync.setPaused(true, publish);
  for (let pass = 1; pass <= 3; pass++) {
    for (const view of views) sync.enqueue({ ...view, room: { ...view.room, online: pass } }, publish);
    t.mock.timers.tick(1000);
  }
  assert.equal(sync.enqueue({ room: { id: "unknown" } }, publish), false);
  assert.equal(publications.length, 0);
  sync.setPaused(false, publish);
  sync.setPaused(false, publish);
  t.mock.timers.tick(1000);
  assert.equal(publications.length, 1);
  assert.equal(publications[0].length, views.length);
  assert.ok(publications[0].every(view => view.room.online === 3));
  sync.enqueue(views[1], publish);
  sync.dispose();
  t.mock.timers.tick(1000);
  assert.equal(publications.length, 1);
});

test("media thumbnail batches apply the latest URL once and reuse untouched rows", () => {
  const items = Array.from({length: 10000}, (_, i) => ({ id: String(i), thumbnailUrl: null }));
  const batch = new Map([["missing", "unknown"]]);
  assert.equal(applyThumbnails(items, batch), items);
  for (let i = 0; i < 5000; i++) batch.set(String(i % 1000), String(i));
  const next = applyThumbnails(items, batch);
  for (let i = 0; i < 1000; i++) {
    assert.equal(next[i].thumbnailUrl, String(4000 + i));
    assert.equal(items[i].thumbnailUrl, null);
  }
  assert.equal(next[9999], items[9999]);
  assert.equal(applyThumbnails(next, batch), next);
});

test("live and recording priority preserve numeric, stable name order in both directions", () => {
  const views = sample(1000, 50).map((v, i) => ({
    room: { ...v.room, hostName: "Host" + (i % 23) },
    recording: i % 3 === 0 ? {} : null,
  }));
  let prev = roomListIndex(views, { ...criteria, sort: null });
  for (const key of ["live", "record"]) for (const dir of ["asc", "desc"]) {
    const current = roomListIndex(views, { ...criteria, sort: { key, dir } }, prev);
    const rank = v => Number(key === "live" ? v.room.isLive : Boolean(v.recording));
    const expected = views.slice().sort((a, b) =>
      (rank(b) - rank(a)) * (dir === "asc" ? 1 : -1) ||
      criteria.collator.compare(a.room.hostName, b.room.hostName));
    assert.deepEqual(current.shown.map(i => views[i].room.id), expected.map(v => v.room.id));
    assert.equal(current.byName, prev.byName);
    prev = current;
  }
});
