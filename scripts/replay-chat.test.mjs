import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  FOLLOW_LIMIT, REPLAY_PAGE, createReplaySearch, currentReplayWindow, matchPieces, replayCursor, replayPageOffset,
  replayTarget, replayTime, searchStep,
} from "../src/features/media/replayChat.ts";

test("列表时间与播放器一致，跳转保留原始毫秒，不预减也不取整", () => {
  assert.equal(replayTime(0), "0:00");
  assert.equal(replayTime(138350), "2:18");
  assert.equal(replayTime(59999), "1:00");
  assert.equal(replayTime(3600001), "1:00:00");
  assert.equal(replayTime(6521), replayTime(6543));
  for (const ms of [0, 1, 6521, 6543, 138350, 209350, 244049]) {
    assert.equal(replayTarget(ms, 244050), ms);
    assert.equal(replayTarget(ms, 0), ms);
  }
  for (const ms of [-1, 0.8, 244050, 300000, NaN, Infinity]) assert.equal(replayTarget(ms, 244050), null);
});

test("暂停、前后拖动、同毫秒和长轨只展示到当前时刻", () => {
  const messages = [0, 6807, 6873, 6873, 6874, 26105].map(offsetMs => ({ offsetMs }));
  for (const [ms, count] of [[0,1],[6806.9,1],[6807,2],[6873,4],[6873,4],[30000,6],[6873,4],[1,1]]) {
    assert.equal(replayCursor(messages, ms), count);
  }
  assert.equal(replayCursor([], 1000), 0);
  const long = Array.from({ length: 40000 }, (_, i) => ({ offsetMs: i * 10 }));
  const cursor = replayCursor(long, 301000);
  const visible = long.slice(cursor - FOLLOW_LIMIT, cursor);
  assert.equal(visible.length, 200);
  assert.equal(visible.at(-1).offsetMs, 301000);
});

test("匹配文字为字面量，保留原文和大小写，不把内容当成标记", () => {
  assert.deepEqual(matchPieces("aDC + ADC", "adc"), ["","aDC"," + ","ADC",""]);
  assert.deepEqual(matchPieces("绕后绕后", "绕后"), ["","绕后","","绕后",""]);
  for (const literal of ["[笑]",".*", "(a|b)", "$1", "\\", "<b>", "✌️"]) {
    const text = "前" + literal + "后";
    assert.deepEqual(matchPieces(text, literal), ["前",literal,"后"]);
  }
  assert.deepEqual(matchPieces("a", ""), ["a"]);
});

test("跨页检索保留绝对序号，正反遍历不遗漏、重复或越界", () => {
  assert.equal(REPLAY_PAGE, 100);
  assert.equal(searchStep(-1, -1, 225, 0), 224);
  assert.equal(searchStep(-1, 1, 225, 100), 100);
  assert.equal(searchStep(-1, -1, 225, 100), 199);
  assert.equal(searchStep(100, -1, 225, 100), 99);
  assert.equal(searchStep(199, 1, 225, 100), 200);
  assert.equal(searchStep(-1, -1, 225, 200), 224);
  for (const total of [0,1,99,100,101,200,225]) {
    for (const d of [1,-1]) {
      let i = -1;
      for (let n = 0; n < total; ++n) {
        i = searchStep(i, d, total);
        assert.equal(i, d > 0 ? n : total - n - 1);
        const inPage = i - replayPageOffset(i);
        assert.ok(inPage >= 0 && inPage < REPLAY_PAGE);
      }
      assert.equal(searchStep(i, d, total), null);
    }
  }
});

test("回放共用可播轨和工作区全屏，普通与搜索跳转均按所属片段处理", () => {
  const read = path => readFileSync(new URL("../src/features/" + path, import.meta.url), "utf8");
  const page = read("media/RoomRecordingsPage.tsx");
  const list = read("media/ReplayDanmakuList.tsx");
  const player = read("watch/Player.tsx");
  assert.match(page, /workspaceFullscreen=\{isTauri\(\)/);
  assert.match(page, /!options\?\.jump && Boolean\(options\?\.allowOverlap\)/);
  assert.match(page, /requestPlayback\(item.id, options\?\.jump\?\.positionMs \?\? null, variant\)/);
  assert.match(page, /startPaused: options\?\.jump\?\.startPaused/);
  assert.match(page, /!burnedVariant && showOverlay/);
  assert.match(page, /chatOpen && chatHandle.current\?\.clear\(\)/);
  assert.match(player, /seekWithinWindow\(video, targetMs\)/);
  assert.match(list, /jump\(hit.sessionId, hit.message.offsetMs\)/);
  assert.match(list, /jump\(sessionId, message.offsetMs\)/);
  assert.match(list, /if \(cancelled\) return/);
  assert.match(list, /selection\.containsNode/);
  assert.doesNotMatch(list, /dangerouslySetInnerHTML|onDanmakuBatch/);
});

test("定位未完成就查看更早弹幕时，迟到的 seeked 不会重建列表，手动跳转会恢复跟随", () => {
  const read = path => readFileSync(new URL("../src/features/" + path, import.meta.url), "utf8");
  const page = read("media/RoomRecordingsPage.tsx");
  const player = read("watch/Player.tsx");
  const list = read("media/ReplayDanmakuList.tsx");
  assert.match(page, /onManualSeek=\{followReplayChat\}/);
  assert.match(page, /onSeeked=\{\(\) => setSeekRevision/);
  assert.match(page, /<ReplayDanmakuList\b[^]*?revision=\{chatRevision\}/);
  assert.match(list, /const timelineKey = JSON.stringify\(\[props.sessionId, props.trackSource, props.revision\]\)/);
  assert.match(list, /<Timeline key=\{timelineKey\}/);
  assert.match(player, /if \(target !== null\) onManualSeek\?\.\(\)/);
  assert.match(player, /const seekBy = [^]*?onManualSeek\?\.\(\)/);
  assert.doesNotMatch(player.slice(player.indexOf("onSeeked={(event)")), /onManualSeek/);
});

test("输入后立即按回车等待本次结果，清空、切换范围或隐藏侧栏不沿用待跳转项", () => {
  const list = readFileSync(new URL("../src/features/media/ReplayDanmakuList.tsx", import.meta.url), "utf8");
  assert.match(list, /pending.current = direction === 1 \? "first" : "last"/);
  assert.match(list, /pending.current = null;\s*\}, \[timelineKey, visible, switching\]\)/);
  assert.match(list, /if \(target === null \|\| !visible \|\| !page\) return/);
  assert.match(list, /<Results key=\{JSON.stringify\(\[props.groupId, scopeId, word, props.variant\]\)/);
  assert.match(list, /if \(e.nativeEvent.isComposing \|\| composing.current \|\| e.keyCode === 229\) return/);
});

test("跨段跳转期间关闭、改点别段或拖回当前画面，旧任务不能保留加载状态或接管连播", () => {
  const page = readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  const section = (from, to) => {
    const start = page.indexOf(from);
    const end = page.indexOf(to, start + 1);
    assert.ok(start >= 0 && end > start);
    return page.slice(start, end);
  };
  const close = section("const closePlay =", "const acceptPlayback =");
  assert.match(close, /playSeqRef.current \+= 1[\s\S]*desiredPlayRef.current = null[\s\S]*setPlayBusy\(null\)/);
  assert.match(page, /if \(fullscreenRef.current\) \{[^}]*\}\s*void closePlay\(\)/);
  const restore = section("const retainCurrentPlayback =", "const followReplayChat =");
  assert.match(restore, /if \(seq !== playSeqRef.current\) return/);
  assert.match(restore, /id: current.item.id, variant: current.variant, seq/);
  assert.match(page, /const restoreOwnDesired = \(\) => retainCurrentPlayback\(seq\)/);
  assert.match(page, /retainCurrentPlayback\(\+\+playSeqRef.current\)/);
  assert.match(page, /if \(desiredPlayRef.current\?\.id === playing.item.id\) void seekTo/);
  assert.doesNotMatch(page, /desiredPlayRef.current = prevDesired/);
});

test("回放窗口只向本次播放、当前轨道和覆盖时间内的列表与画面提供数据", () => {
  const source = JSON.stringify(["first", "A", "trackA"]);
  const loaded = { source, from: 300, to: 120300, messages: [{ offsetMs: 350 }], failed: false };
  for (const time of [300, 350.9, 120300]) assert.equal(currentReplayWindow(loaded, source, time), loaded);
  for (const time of [299.9, 120301, NaN]) assert.equal(currentReplayWindow(loaded, source, time), null);
  for (const key of [null, ...[
    ["first", "B", "trackB"], ["first", "A", "trackC"], ["reopened", "A", "trackA"],
  ].map(parts => JSON.stringify(parts))]) {
    assert.equal(currentReplayWindow(loaded, key, 350), null);
    assert.equal(currentReplayWindow({ ...loaded, failed: true }, key, 350), null);
  }
  assert.equal(currentReplayWindow(null, source, 350), null);
});

test("翻页复用本次查询，关闭后迟到的申请只释放自身，重复关闭无副作用", async () => {
  let start;
  const closed = [];
  const search = createReplaySearch(() => new Promise(resolve => { start = resolve; }), async id => { closed.push(id); });
  const first = search.acquire();
  const finishFirst = start;
  assert.equal(search.acquire(), first);
  search.dispose();
  search.dispose();
  const second = search.acquire();
  start(2);
  finishFirst(1);
  await Promise.all([first, second]);
  assert.deepEqual(closed, [1]);
  assert.equal(search.acquire(), second);
  search.dispose();
  search.dispose();
  await Promise.resolve();
  assert.deepEqual(closed, [1, 2]);
});

test("详情借用侧栏时卸载列表与检索，返回同场保留关键词，关闭和换场清除整个状态", () => {
  const read = name => readFileSync(new URL("../src/features/media/" + name, import.meta.url), "utf8");
  const page = read("RoomRecordingsPage.tsx");
  const list = read("ReplayDanmakuList.tsx");
  assert.match(page, /supportsChat && chatEnabled && \(\s*<ReplayDanmakuList\s+key=\{playingGroupId\}/);
  assert.match(page, /const chatOpen = supportsChat && chatEnabled && !infoOpen/);
  assert.match(list, /const \[word, setWord\][^]+?if \(!props.visible\) return null;\s*return \(\s*<aside/);
  assert.match(list, /useLayoutEffect\(\(\) => \(\) => search.dispose\(\), \[search\]\)/);
});

test("旧搜索申请失败不能清空新句柄，当前申请失败后允许重试", async () => {
  let fail;
  let count = 0;
  const search = createReplaySearch(() => {
    count += 1;
    return count === 3 ? Promise.resolve(3) : new Promise((_, reject) => { fail = reject; });
  }, async () => {});
  const first = search.acquire();
  const rejectOld = fail;
  search.dispose();
  const next = search.acquire();
  rejectOld(new Error("old"));
  await assert.rejects(first, /old/);
  assert.equal(search.acquire(), next);
  fail(new Error("current"));
  await assert.rejects(next, /current/);
  assert.equal(await search.acquire(), 3);
  search.dispose();
});

test("主文件离线时，手动回放可选独立原片，不改变自动连播的准入条件", async () => {
  const { manualReplayVariant } = await import("../src/features/media/replayChat.ts");
  const { isAutoNextClipReady, resolveSameGroupNext } = await import("../src/features/media/sameGroupAutoNext.ts");
  const main = { id: "a", groupId: "a", clipIndex: 0, clipCount: 2, hasFile: true, hasSource: true, status: "finished", postState: "done" };
  const source = { ...main, id: "b", clipIndex: 1, hasFile: false };
  assert.equal(manualReplayVariant(main), "main");
  assert.equal(manualReplayVariant(main, "source"), "source");
  assert.equal(manualReplayVariant({ ...main, hasSource: false }, "source"), "main");
  assert.equal(manualReplayVariant({ ...main, hasBurn: true }, "burn"), "burn");
  for (const preferred of ["main", "source", "burn"]) {
    assert.equal(manualReplayVariant(source, preferred), "source");
    assert.equal(manualReplayVariant({ ...source, hasSource: false }, preferred), null);
    assert.equal(manualReplayVariant({ ...source, sourceDeleted: true }, preferred), null);
    assert.equal(manualReplayVariant({ ...source, status: "recording" }, preferred), null);
  }
  assert.equal(isAutoNextClipReady(source), false);
  assert.equal(resolveSameGroupNext("a", [main, source], "a").kind, "missing");
});

test("只有烧录版时允许手动回放，禁止自动跳转、合并和以烧录版为处理输入", async () => {
  const { manualReplayVariant, replayStopReason, mergeBlockReason, hasOriginalVideo } = await import("../src/features/media/replayChat.ts");
  const { isAutoNextClipReady } = await import("../src/features/media/sameGroupAutoNext.ts");
  const burn = { hasFile: false, hasSource: false, hasBurn: true, status: "finished", postState: "done", clipIndex: 1, clipCount: 2 };
  for (const preferred of ["main", "source", "burn"]) {
    assert.equal(manualReplayVariant(burn, preferred), "burn");
    assert.equal(manualReplayVariant({ ...burn, status: "recording" }, preferred), null);
    assert.equal(manualReplayVariant({ ...burn, hasSource: true, sourceDeleted: true }, preferred), "burn");
  }
  assert.equal(manualReplayVariant({ ...burn, hasSource: true }), "source");
  assert.equal(manualReplayVariant({ ...burn, hasSource: true }, "burn"), "burn");
  assert.equal(manualReplayVariant({ ...burn, hasFile: true }), "main");
  assert.equal(hasOriginalVideo(burn), false);
  assert.equal(hasOriginalVideo({ ...burn, hasSource: true }), true);
  assert.equal(isAutoNextClipReady(burn), false);
  assert.equal(replayStopReason(true, false, "burn"), "media.autoNextBurnOnly");
  assert.equal(mergeBlockReason([{ ...burn, clipIndex: 0, hasFile: true }, burn]), "media.mergeIncomplete");
});

test("缺段时标号按原片号计算，现存数量独立，合并区分缺记录与缺主文件", async () => {
  const { replayClipTotal, mergeBlockReason } = await import("../src/features/media/replayChat.ts");
  const clip = (clipIndex, clipCount = 2) => ({ clipIndex, clipCount, hasFile: true });
  const retained = [clip(1), clip(2)];
  assert.equal(replayClipTotal(retained[0], retained), 3);
  assert.equal(replayClipTotal(retained[1], retained), 3);
  assert.equal(replayClipTotal(clip(2, 1), []), 3);
  assert.equal(replayClipTotal(clip(0, 80), [clip(0, 80)]), 80);
  assert.equal(replayClipTotal(clip(0, 1), []), 1);
  assert.equal(mergeBlockReason(retained), "media.mergeRecordGap");
  assert.equal(mergeBlockReason([clip(0), clip(2)]), "media.mergeRecordGap");
  assert.equal(mergeBlockReason([clip(0), clip(1, 3)]), "media.mergeRecordGap");
  assert.equal(mergeBlockReason([clip(0)]), "media.mergeRecordGap");
  assert.equal(mergeBlockReason([clip(0), { ...clip(1), hasFile: false }]), "media.mergeIncomplete");
  assert.equal(mergeBlockReason([clip(0), clip(1)]), null);
});

test("源文件离线与确认删除用不同状态，恢复后可重新定位", async () => {
  const { sourceStatusKey } = await import("../src/features/media/replayChat.ts");
  assert.equal(sourceStatusKey({ hasSource: false, sourceDeleted: false }), "media.fileMissing");
  assert.equal(sourceStatusKey({ hasSource: false, sourceDeleted: true }), "media.sourceDeleted");
  assert.equal(sourceStatusKey({ hasSource: true, sourceDeleted: false }), null);
});

test("弹幕窗口、向前翻阅和检索使用相同版本，跨段按实际打开后的时长复查", () => {
  const read = name => readFileSync(new URL("../src/features/media/" + name, import.meta.url), "utf8");
  const page = read("RoomRecordingsPage.tsx");
  const list = read("ReplayDanmakuList.tsx");
  assert.match(page, /mediaDanmaku\(playingItemId, from, to, playingVariant\)/);
  assert.match(list, /mediaDanmaku\(sessionId, before, to, variant\)/);
  assert.match(list, /mediaSearchDanmaku\(request, groupId, sessionId, word, offset, REPLAY_PAGE, variant\)/);
  assert.doesNotMatch(page, /replayTarget\(ms, clip.durationMs\)/);
  assert.match(page, /replayTarget\(options.jump.positionMs, resolved.durationMs\)/);
});

test("连播停止时区分当前段缺主文件、下一段仅有原片与普通缺段", async () => {
  const { replayStopReason } = await import("../src/features/media/replayChat.ts");
  assert.equal(replayStopReason(false, true), "media.autoNextCurrentMissing");
  assert.equal(replayStopReason(true, false), "media.autoNextSourceOnly");
  assert.equal(replayStopReason(true, true), "media.autoNextMissing");
  assert.equal(replayStopReason(true), "media.autoNextMissing");
});

test("原片可手动回放不代表可合并，合并和重试都提示补齐主文件", () => {
  const page = readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  const merge = page.slice(page.indexOf("const prepareMerge ="), page.indexOf("const fileFiltersActive ="));
  assert.match(merge, /const blocked = mergeBlockReason\(ordered\);\s*if \(blocked\) return \{ blocked \};/);
  assert.equal(merge.match(/notify\.error\(t\(plan\.blocked\), t\("media\.mergeFailed"\)\)/g)?.length, 2);
});

test("失效记录只对完整、空闲且所有版本均缺失的分组开放", async () => {
  const { missingRecordingState } = await import("../src/features/media/replayChat.ts");
  const gone = {
    status: "finished", postState: "done", burnState: "none", hasFile: false, hasSource: false,
    hasBurn: false, sourceDeleted: false, thumbnailUrl: "cached.jpg",
  };
  assert.equal(missingRecordingState([], 1), null);
  assert.equal(missingRecordingState([gone], 2), "partial");
  assert.equal(missingRecordingState([gone, gone], 2), "missing");
  assert.equal(missingRecordingState([{ ...gone, sourceDeleted: true }], 1), "missing");
  for (const patch of [
    { hasFile: true }, { hasSource: true }, { hasBurn: true },
    { status: "recording" }, { burnState: "running" },
    ...["recording", "sealed", "posting", "validating", "committing"].map((postState) => ({ postState })),
  ]) {
    assert.equal(missingRecordingState([gone, { ...gone, ...patch }], 2), null);
  }
});

test("删除、移入回收站和仅移除记录需要单独确认，重开详情不沿用旧确认", () => {
  const page = readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(page, /confirmGroupDelete|confirmSourceDelete/);
  assert.match(page, /!infoOpen \|\| playing\?\.playbackId !== removal.playbackId/);
  assert.match(page, /removalRef.current !== request[\s\S]+?changeRemoval\(null\)/);
  assert.match(page, /if \(kind === "permanent"\) await closePlay\(\)/);
  assert.match(page, /mediaDeleteGroup\(groupId, request.ids, kind\)/);
  assert.match(page, /missingState \? \([\s\S]+?FileQuestion[\s\S]+?\) : cover \? \(/);
  assert.match(page, /!missingState \? <span[^>]*>\{formatSize\(group.size\)/);
  assert.match(page, /missingState === "missing" \? \(\s*<Button[\s\S]+?kind: "forget"/);
  const ipc = readFileSync(new URL("../src/lib/ipc.ts", import.meta.url), "utf8");
  assert.match(ipc, /expectedIds, deleteFile: mode === "permanent"/);
  for (const lang of ["zh-CN", "en-US"]) {
    const { media } = JSON.parse(readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url)));
    assert.match(media.deleteAllBody, /无法恢复|cannot be undone/);
    assert.match(media.forgetBody, /不删除任何文件|files on disk untouched/);
    assert.match(media.deleteSourceTitle, /回收站|trash/);
    assert.equal(new Set([media.forget, media.confirmDeleteSource, media.confirmDeleteAll]).size, 3);
  }
});

test("确认操作只执行一次，不跨房间、回放、弹窗或操作类型", async () => {
  const { stripTypeScriptTypes } = await import("node:module");
  const page = readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  const start = page.indexOf("const confirmRemoval =");
  const code = stripTypeScriptTypes(page.slice(start, page.indexOf("const prepareMerge =", start)));
  async function confirm(kind, override = {}) {
    const calls = [];
    const item = { roomId: "room", groupId: "group", id: "second" };
    const request = { kind, item, playbackId: "current", ids: ["first", "second"] };
    const removalRef = { current: request };
    const noop = () => {};
    const deps = {
      removalRef, busy: null, playBusy: null, theaterWriteRef: { current: false },
      changeRemoval: value => { removalRef.current = value; },
      hostId: "room", infoOpen: true, canDeleteSource: true,
      playingRef: { current: kind === "forget" ? null : { playbackId: "current" } },
      deleteSource: clip => calls.push(["source", clip.id]),
      closePlay: () => calls.push(["close"]),
      mediaDeleteGroup: (...args) => calls.push(args),
      setBusy: noop, expandedGroupIdsRef: { current: new Set() }, forgetSummary: noop,
      setMergeConfirm: noop, notify: { success: noop, error: err => { throw err; } },
      t: noop, loadFiles: noop, ...override,
    };
    const run = new Function(...Object.keys(deps), code + "\nreturn confirmRemoval;")(...Object.values(deps));
    await Promise.all([run(request), run(request)]);
    return calls;
  }
  assert.deepEqual(await confirm("source"), [["source", "second"]]);
  assert.deepEqual(await confirm("permanent"), [["close"], ["group", ["first", "second"], "permanent"]]);
  assert.deepEqual(await confirm("forget"), [["group", ["first", "second"], "forget"]]);
  for (const kind of ["source", "permanent", "forget"]) {
    for (const state of [
      { removalRef: { current: null } }, { hostId: "other" }, { busy: "merge" },
      { playingRef: { current: { playbackId: "next" } } }, { theaterWriteRef: { current: true } },
    ]) assert.deepEqual(await confirm(kind, state), []);
  }
  assert.deepEqual(await confirm("source", { canDeleteSource: false }), []);
  assert.deepEqual(await confirm("permanent", { infoOpen: false }), []);
});
