// 单独运行 node --expose-gc scripts/monitor-soak.mjs。只推进本测试的时钟，不访问平台。
import assert from "node:assert/strict";
import test from "node:test";
import { RoomViewSync } from "../src/features/monitor/roomViewPatch.ts";
import { roomListIndex } from "../src/features/monitor/roomListIndex.ts";

const platforms = ["bilibili", "douyu", "huya", "douyin", "soop"];
const rooms = 10_000;
const interval = 30;
const perHour = 3600 / interval;
const visibleRounds = 2400 / interval;
const criteria = {
  platform: "all", tag: "all", query: "", onlyRecording: false,
  collator: new Intl.Collator("zh-CN", { numeric: true }),
  sort: { key: "live", dir: "asc" },
  platformText: key => key,
};

function view(i, round) {
  // 每小时额外轮换一次，整点不能恰好回到与上一小时相同的排序。
  const phase = i + round + Math.floor(round / perHour);
  return {
    room: {
      id: String(i), platform: platforms[i % platforms.length], hostName: "Host" + i,
      lastCheckedAt: round * interval, isLive: phase % 10 < 3,
    },
    recording: phase % 20 === 0 ? { sessionId: String(round) } : null,
  };
}

// 每轮每间房只更新一次。分散模式按连续区段分片，避免同平台集中在相同秒。
for (const [hours, slices] of [[24, interval], [72, 1]]) {
  test(hours + "h / 10000 rooms / " + slices + " batches per 30s", async t => {
    const start = Date.UTC(2026, 11, 31);
    t.mock.timers.enable({ apis: ["setTimeout", "Date"], now: start });
    const sync = new RoomViewSync();
    sync.current = Array.from({ length: rooms }, (_, i) => view(i, 0));
    let index = roomListIndex(sync.current, criteria);
    let publications = 0;
    let events = 0;
    const publish = rows => {
      index = roomListIndex(rows, criteria, index);
      publications++;
    };
    const heap = [];
    for (let hour = 0; hour < hours; hour++) {
      // 挂起一次旧快照。下一份快照先完成时，旧请求必须失效。
      const initial = sync.current;
      const late = Promise.withResolvers();
      const old = sync.refresh(() => late.promise);
      const before = publications;
      for (let step = 0; step < perHour; step++) {
        const round = hour * perHour + step + 1;
        if (step === visibleRounds) sync.setPaused(true, publish);
        const refresh = step === 0 ? sync.refresh(async () => initial) : null;
        for (let s = 0; s < slices; s++) {
          const end = Math.floor((s + 1) * rooms / slices);
          for (let i = Math.floor(s * rooms / slices); i < end; i++) {
            if (!sync.enqueue(view(i, round), publish)) assert.fail("lost room " + i);
            events++;
          }
          t.mock.timers.tick(interval * 1000 / slices);
        }
        if (refresh) {
          const rows = await refresh;
          assert.ok(rows.every(row => row.room.lastCheckedAt === round * interval));
          late.resolve(initial);
          assert.equal(await old, rows);
        }
      }
      assert.equal(publications - before, visibleRounds * slices);
      sync.setPaused(false, publish);
      assert.equal(publications - before, visibleRounds * slices + 1);
      assert.equal(Date.now() - start, (hour + 1) * 3600_000);
      const round = (hour + 1) * perHour;
      assert.equal(index.views, sync.current);
      assert.equal(index.views.length, rooms);
      assert.equal(index.recordingCount, rooms / 20);
      for (const platform of platforms) assert.equal(index.counts[platform], rooms / platforms.length);
      const expected = [[], []];
      for (let i = 0; i < rooms; i++) {
        const next = view(i, round);
        const row = index.views[i];
        assert.equal(row.room.id, next.room.id);
        assert.equal(row.room.lastCheckedAt, next.room.lastCheckedAt);
        assert.equal(row.room.isLive, next.room.isLive);
        assert.equal(row.recording?.sessionId, next.recording?.sessionId);
        expected[next.room.isLive ? 0 : 1].push(i);
      }
      assert.deepEqual(index.shown, expected.flat());
      if (globalThis.gc && (hour === 0 || (hour + 1) % 12 === 0)) {
        globalThis.gc();
        heap.push([hour + 1, Math.round(process.memoryUsage().heapUsed / 1048576 * 10) / 10]);
      }
    }
    assert.equal(events, hours * perHour * rooms);
    const count = publications;
    sync.dispose();
    t.mock.timers.tick(3600_000);
    assert.equal(publications, count);
    t.diagnostic(JSON.stringify({ hours, events, publications, heapMiBByHour: heap }));
  });
}
