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
  assert.match(list, /<Results key=\{JSON.stringify\(\[props.groupId, scopeId, word\]\)/);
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
  assert.match(page, /chatEnabled && \(\s*<ReplayDanmakuList\s+key=\{playingGroupId\}/);
  assert.match(page, /const chatOpen = chatEnabled && !infoOpen/);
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
