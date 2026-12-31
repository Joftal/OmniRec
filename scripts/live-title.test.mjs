import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import {
  confirmedRoomTitle,
  displayRoomTitle,
  isLiveTitleMissing,
} from "../src/features/monitor/roomTitleState.ts";
import { RoomViewSync } from "../src/features/monitor/roomViewPatch.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));

const liveView = (platform, overrides = {}) => ({
  recording: null,
  error: null,
  titleState: null,
  titleMissing: true,
  ...overrides,
  room: {
    id: `room-${platform}`,
    platform,
    roomKey: "12345",
    canonicalUrl: `https://example.test/${platform}/12345`,
    title: "昨日重播",
    hostName: "测试主播",
    note: "老观众",
    tags: "赛事, 重播",
    areaName: "电竞",
    isLive: true,
    ...overrides.room,
  },
});

test("doc 289 live titleMissing hides unconfirmed titles on all four platforms", () => {
  for (const platform of ["bilibili", "douyu", "huya", "douyin"]) {
    const missing = liveView(platform);
    assert.equal(isLiveTitleMissing(missing), true);
    assert.equal(confirmedRoomTitle(missing), "");
    assert.equal(displayRoomTitle(missing, "本场标题暂缺", missing.room.hostName), "本场标题暂缺");

    const confirmed = liveView(platform, {
      titleMissing: false,
      room: { title: "今晚决赛" },
    });
    assert.equal(confirmed.room.isLive, true);
    assert.equal(isLiveTitleMissing(confirmed), false);
    assert.equal(confirmedRoomTitle(confirmed), "今晚决赛");
    assert.equal(displayRoomTitle(confirmed, "本场标题暂缺", confirmed.room.hostName), "今晚决赛");
  }
});

test("doc 289 offline and historical views keep their saved title even if a stale flag remains", () => {
  const offline = liveView("bilibili", {
    room: { isLive: false, title: "历史录像标题" },
    titleMissing: true,
  });
  assert.equal(isLiveTitleMissing(offline), false);
  assert.equal(confirmedRoomTitle(offline), "历史录像标题");
  assert.equal(displayRoomTitle(offline, "本场标题暂缺", offline.room.roomKey), "历史录像标题");

  const emptyConfirmed = liveView("douyin", {
    titleMissing: false,
    room: { title: "", isLive: true },
  });
  assert.equal(displayRoomTitle(emptyConfirmed, "本场标题暂缺", emptyConfirmed.room.roomKey), "12345");
});

test("doc 289 both pages display and search the confirmed title only", () => {
  for (const file of ["monitor/MonitorPage", "watch/WatchPage"]) {
    const source = read(`../src/features/${file}.tsx`);
    const search = file.startsWith("monitor/") ? read("../src/features/monitor/roomListIndex.ts") : source;
    assert.match(search, /confirmedRoomTitle\(view\)(,\s*room\.hostName|\.toLowerCase\(\)\.includes\(needle\))/);
    assert.match(source, /displayRoomTitle\(view, t\("monitor\.titleMissing"\)/);
    assert.match(source, /roomSync\.enqueue\(view, set(?:Views|Rooms)\)/);
    assert.match(source, /roomSync\.refresh\(roomsList\)/);
  }
  assert.equal(zh.monitor.titleMissing, "本场标题暂缺");
  assert.ok(en.monitor.titleMissing.length > 0);
});

test("doc 289 a same-text confirmation beats a late snapshot without refreshing other rows", async () => {
  for (const platform of ["bilibili", "douyu", "huya", "douyin"]) {
    const sync = new RoomViewSync();
    const missing = liveView(platform);
    const other = liveView("other");
    const confirmed = { ...missing, titleMissing: false, titleState: "excluded" };
    const firstLoad = sync.refresh(async () => [missing, other]);
    assert.equal(sync.enqueue(confirmed, () => {}), false);
    await firstLoad;
    assert.equal(confirmedRoomTitle(sync.current[0]), "昨日重播");
    assert.equal(sync.current[0].titleState, "excluded");
    const unchanged = sync.current;
    assert.equal(sync.enqueue({ ...confirmed }, () => {}), true);
    assert.equal(sync.current, unchanged);
    const reload = sync.refresh(async () => [confirmed, { ...other }]);
    sync.enqueue(missing, () => {});
    await reload;
    assert.equal(confirmedRoomTitle(sync.current[0]), "");
    assert.equal(sync.current[1], other);
    await sync.refresh(async () => [confirmed, other]);
    assert.equal(sync.current[0].titleMissing, false);
  }
});

test("doc 289 concurrent snapshots cannot undo a newer removal or lock out a later refresh", async () => {
  const sync = new RoomViewSync();
  const view = liveView("douyin");
  const delayed = Promise.withResolvers();
  const older = sync.refresh(() => delayed.promise);
  const newer = sync.refresh(async () => []);
  sync.enqueue(view, () => {});
  await newer;
  delayed.resolve([view]);
  await older;
  assert.deepEqual(sync.current, []);
  await assert.rejects(sync.refresh(async () => { throw new Error("offline"); }));
  await sync.refresh(async () => [view]);
  assert.deepEqual(sync.current, [view]);
});

test("doc 289 disabling auto-record is distinct from stopping", () => {
  const monitor = read("../src/features/monitor/MonitorPage.tsx");
  assert.equal(monitor.match(/isRecording \? "monitor\.autoRecordDisabledRecording"/g)?.length, 2);
  for (const { monitor: text } of [zh, en]) {
    assert.equal(text.stop, text.stopRecord);
    for (const hint of [text.tipAuto, text.autoRecordDisabledRecording]) {
      assert.match(hint, /当前录像继续|current recording continues/i);
      assert.ok(hint.includes(text.stopRecord));
    }
    assert.match(text.autoRecordDisabled, /手动开录|manually/);
    assert.match(text.addAutoRecordHint, /手动开录|manually/);
  }
});
