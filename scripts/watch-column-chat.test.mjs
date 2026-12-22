import assert from "node:assert/strict";
import test from "node:test";
import { buildTree, portraitTree, updateRatio, computeLayout, serializeLayout, parseLayout } from "../src/features/watch/split.ts";
import { chatBounds, columnLayout, createColumnReader, isColumnLayout, readingStatus } from "../src/features/watch/columnChat.ts";
import { createLiveDanmaku, HISTORY_LIMIT } from "../src/features/watch/liveDanmaku.ts";

test("分列按真实切分方向判定，兼容左右默认布局、列宽调整及旧布局恢复", () => {
  assert.equal(isColumnLayout(buildTree(1)), false);
  assert.equal(isColumnLayout(buildTree(2)), true);
  assert.equal(isColumnLayout(buildTree(2, "alt")), false);
  for (const n of [3, 4]) {
    for (const style of ["default", "alt"]) assert.equal(isColumnLayout(buildTree(n, style)), false);
    const columns = updateRatio(portraitTree(n), "", .42);
    const rooms = Array.from({ length: n }, (_, i) => String(i));
    const restored = parseLayout(serializeLayout(n, columns, rooms));
    assert.equal(isColumnLayout(restored.tree), true);
    assert.equal(isColumnLayout({ ...columns, b: { ...columns.b, dir: "col" } }), false);
  }
});

test("先等真实尺寸，横屏、方形和竖屏独立判断，单路可覆盖自动选择", () => {
  const layout = (ratio, pref = "auto") => columnLayout(pref, ratio, 496, 864, false);
  for (const unknown of [0, NaN, Infinity, -1]) assert.equal(layout(unknown), null);
  assert.deepEqual(layout(9 / 16), { inside: true, videoHeight: 864 });
  assert.deepEqual(layout(9 / 16, "below"), { inside: false, videoHeight: 684 });
  assert.deepEqual(layout(16 / 9), { inside: false, videoHeight: 279 });
  assert.deepEqual(layout(16 / 9, "inside"), { inside: true, videoHeight: 864 });
  assert.deepEqual(layout(1), { inside: false, videoHeight: 496 });
  assert.equal(layout(1088 / 1920).inside, true);
});

test("窄格与矮格自动让出下置，手选下置保留控件高度，空间恢复后还原", () => {
  // 自动：普通横屏/方形正常下置；过窄或视频高度不足 162（含边框余量）改用画内。
  assert.deepEqual(columnLayout("auto", 16/9, 200, 400, false), { inside: true, videoHeight: 400 });
  assert.deepEqual(columnLayout("auto", 1, 161, 600, false), { inside: true, videoHeight: 600 });
  assert.deepEqual(columnLayout("auto", 1, 162, 600, false), { inside: false, videoHeight: 162 });
  assert.deepEqual(columnLayout("auto", 1, 400, 341, false), { inside: true, videoHeight: 341 });
  assert.deepEqual(columnLayout("auto", 1, 400, 342, false), { inside: false, videoHeight: 162 });
  // 格高不足 304 时自动画内；收起还保留信息行时边界从 304 起。
  assert.deepEqual(columnLayout("auto", 16/9, 270, 303, true), { inside: true, videoHeight: 303 });
  assert.deepEqual(columnLayout("auto", 16/9, 270, 304, true), { inside: false, videoHeight: 264 });
  // 手选下置仍优先：窄横屏也下置，并给控件保留 162 像素。
  assert.deepEqual(columnLayout("below", 16/9, 200, 400, false), { inside: false, videoHeight: 162 });
  // 空间不足时临时借画内保留历史入口，不改变手选偏好；空间恢复后还原下置。
  assert.deepEqual(columnLayout("below", 9/16, 270, 303, false), { inside: true, videoHeight: 303 });
  assert.deepEqual(columnLayout("below", 9/16, 270, 304, false), { inside: false, videoHeight: 162 });
  assert.deepEqual(columnLayout("below", 9/16, 270, 600, false), { inside: false, videoHeight: 420 });
  assert.deepEqual(columnLayout("below", 9/16, 270, 600, true), { inside: false, videoHeight: 560 });
  assert.deepEqual(columnLayout("auto", 9/16, 270, 600, true), { inside: true, videoHeight: 600 });
});

test("双端窗口、全屏、拖列宽及黑边下消息仅落在可见视频内，保留底栏与顶部操作区", () => {
  for (const [width, height] of [[1132,701],[1274,671],[1360,881],[1488,864]]) {
    for (const n of [2,3,4]) {
      const tree = updateRatio(portraitTree(n), "", .39);
      for (const cell of computeLayout(tree,width,height,{gap:0,pad:0}).cells.values()) {
        for (const ratio of [9/16, 1088/1920, 16/9, 1, cell.width/cell.height]) {
          const h = Math.min(cell.height, cell.width / ratio);
          const w = h * ratio;
          const box = { top:(cell.height-h)/2, left:(cell.width-w)/2, width:w, height:h };
          const layer = chatBounds(box);
          assert.equal(layer.left, box.left);
          assert.equal(layer.width, box.width);
          assert.ok(layer.bottom >= Math.max(56,box.top));
          assert.ok(cell.height - layer.bottom - layer.height >= Math.max(40,box.top) - 0.01);
        }
      }
    }
  }
  assert.equal(chatBounds({top:0,left:0,width:179,height:660}).small, true);
  assert.equal(chatBounds({top:0,left:0,width:180,height:168}).small, false);
  assert.equal(chatBounds({top:0,left:0,width:280,height:129}).small, true);
  assert.equal(chatBounds({top:0,left:0,width:280,height:167}).small, true);
  assert.equal(chatBounds({top:0,left:0,width:280,height:168}).small, false);
  assert.equal(chatBounds({top:100,left:0,width:300,height:534}).height, 534);
});

const batch = (n, start = 0) => Array.from({length:n}, (_,i)=>({kind:"chat",content:String(start+i)}));

test("每列阅读互相独立，新增消息只改未读数，换菜单或换布局仍能定位原行", () => {
  const first = createColumnReader(), second = createColumnReader();
  const events = [];
  const off = first.subscribe(() => events.push(first.isReading()));
  const rows = Array.from({length:40}, (_,i)=>({id:i+1}));
  const pos = {id:16,offset:-7,through:40};
  first.move(pos);
  assert.equal(second.isReading(), false);
  const latest = rows.concat([{id:41},{id:42}]);
  const state = readingStatus(latest, first.getPosition());
  assert.deepEqual(state.visible, rows);
  assert.equal(state.index, 15);
  assert.equal(state.unread, 2);
  assert.equal(state.expired, false);
  assert.equal(first.getPosition().offset, -7);
  assert.equal(readingStatus(latest,second.getPosition()).visible,latest);
  first.move(null);
  off();
  first.move(pos);
  assert.deepEqual(events,[true,false]);
});

test("高流量淘汰时退到最早可读行，保留跳过的消息数，不把空列表首次到达当成淘汰", () => {
  const reading = {id:10,offset:-8,through:50};
  const rows = Array.from({length:200},(_,i)=>({id:i+25}));
  const partial = readingStatus(rows,reading);
  assert.equal(partial.index,0);
  assert.equal(partial.expired,true);
  assert.equal(partial.visible[0].id,25);
  assert.equal(partial.visible,rows);
  const burst = rows.map(row=>({id:row.id+300}));
  const gone = readingStatus(burst,reading);
  assert.equal(gone.visible,burst);
  assert.equal(gone.expired,true);
  assert.equal(gone.unread,474);
  assert.equal(readingStatus([{id:1}],{id:0,offset:0,through:0}).expired,false);
});

test("清历史再开后空阅读首批只计当前消息，正常累计、回绕旧锚点失效并保留最近 200 条", async () => {
  const live = createLiveDanmaku("A", "1");
  let send;
  const close = live.connect(async handler => { send = handler; return () => {}; });
  await Promise.resolve();
  live.setHistoryEnabled(true);
  send({roomId:"A", viewGeneration:"1", messages:batch(73)});
  assert.equal(live.getSnapshot().length, 73);
  assert.equal(live.getSnapshot().at(-1).id, 73);

  // 关闭分列清历史并回绕序号；关闭期间消息仍可从订阅者收到，但不写入历史。
  live.setHistoryEnabled(false);
  assert.deepEqual(live.getSnapshot(), []);
  send({roomId:"A", viewGeneration:"1", messages:batch(2)});

  live.setHistoryEnabled(true);
  const emptyReading = {id:0, offset:0, through:0};
  assert.equal(readingStatus(live.getSnapshot(), emptyReading).unread, 0);
  send({roomId:"A", viewGeneration:"1", messages:batch(1)});
  const first = live.getSnapshot();
  assert.deepEqual(first.map(row => row.id), [1]);
  const firstState = readingStatus(first, emptyReading);
  assert.equal(firstState.unread, 1);
  assert.equal(firstState.expired, false);
  assert.equal(firstState.index, 0);
  assert.equal(firstState.visible, first);

  // 正常累计与固定阅读窗口。
  send({roomId:"A", viewGeneration:"1", messages:batch(2)});
  const latest = live.getSnapshot();
  assert.deepEqual(latest.map(row => row.id), [1, 2, 3]);
  const reading = readingStatus(latest, {id:1, offset:-4, through:1});
  assert.equal(reading.unread, 2);
  assert.equal(reading.index, 0);
  assert.deepEqual(reading.visible.map(row => row.id), [1]);
  assert.equal(readingStatus(latest, emptyReading).unread, 3);

  // 超过 200 条时淘汰最早消息，仍保留跳过数量和最早可读行。
  send({roomId:"A", viewGeneration:"1", messages:batch(230, 3)});
  const kept = live.getSnapshot();
  assert.equal(kept.length, HISTORY_LIMIT);
  assert.equal(kept[0].id, 34);
  assert.equal(kept.at(-1).id, 233);
  const evicted = readingStatus(kept, {id:1, offset:-4, through:1});
  assert.equal(evicted.expired, true);
  assert.equal(evicted.unread, 232);
  assert.equal(evicted.index, 0);
  assert.equal(evicted.visible, kept);

  // 序号回绕后旧锚点高于当前序号：不能误配到新列表。
  const wrapped = readingStatus([{id:1}, {id:2}], {id:73, offset:-3, through:73});
  assert.equal(wrapped.expired, true);
  assert.equal(wrapped.unread, 2);
  assert.equal(wrapped.index, 0);
  assert.equal(wrapped.visible.length, 2);

  close();
});

test("重复启停不破坏订阅且每次重新从 1 计数，换房与旧代次批次被拒绝", async () => {
  const live = createLiveDanmaku("A", "1");
  let send;
  let unlistens = 0;
  const close = live.connect(async handler => { send = handler; return () => { unlistens++; }; });
  await Promise.resolve();
  const notices = [];
  const unsubscribe = live.subscribe(messages => notices.push(messages.length));
  for (let round = 0; round < 3; round++) {
    live.setHistoryEnabled(true);
    live.setHistoryEnabled(true);
    send({roomId:"A", viewGeneration:"1", messages:batch(2, round * 2)});
    assert.deepEqual(live.getSnapshot().map(row => row.id), [1, 2]);
    live.setHistoryEnabled(false);
    assert.deepEqual(live.getSnapshot(), []);
    send({roomId:"A", viewGeneration:"1", messages:batch(1)});
  }
  assert.deepEqual(notices, [2, 1, 2, 1, 2, 1]);
  unsubscribe();
  live.setHistoryEnabled(false);
  close();
  close();
  assert.equal(unlistens, 1);
  send({roomId:"A", viewGeneration:"1", messages:batch(1)});
  assert.deepEqual(notices, [2, 1, 2, 1, 2, 1]);

  const next = createLiveDanmaku("B", "2");
  let deliver;
  const closeNext = next.connect(async handler => { deliver = handler; return () => {}; });
  await Promise.resolve();
  next.setHistoryEnabled(true);
  deliver({roomId:"A", viewGeneration:"2", messages:batch(5)});
  deliver({roomId:"B", viewGeneration:"1", messages:batch(5)});
  assert.deepEqual(next.getSnapshot(), []);
  deliver({roomId:"B", viewGeneration:"2", messages:batch(2)});
  assert.deepEqual(next.getSnapshot().map(row => row.id), [1, 2]);
  closeNext();
});

test("四列同步接收时限制每房 200 条，切换消费者不重放，清除历史后旧会话无法污染新房", async () => {
  let releases = 0;
  const pending = Promise.withResolvers();
  const rooms = ["A","B","C","D"].map(roomId=>{
    const live = createLiveDanmaku(roomId,"1");
    let send;
    const close = live.connect(handler=>{send=handler;return pending.promise});
    live.setHistoryEnabled(true);
    return {live,send,close};
  });
  for(const {live,send,close} of rooms){
    for(const roomId of ["A","B","C","D"]) send({roomId,viewGeneration:"1",messages:batch(260)});
    assert.equal(live.getSnapshot().length,HISTORY_LIMIT);
    assert.equal(live.getSnapshot()[0].id,61);
    assert.equal(live.getSnapshot().at(-1).id,260);
    const notices=[];
    const unlisten=live.subscribe(messages=>notices.push(messages.length));
    live.setHistoryEnabled(false);
    assert.deepEqual(live.getSnapshot(),[]);
    send({roomId:live.roomId,viewGeneration:"1",messages:batch(1)});
    assert.deepEqual(notices,[1]);
    assert.deepEqual(live.getSnapshot(),[]);
    unlisten();
    close();
    close();
    send({roomId:live.roomId,viewGeneration:"1",messages:batch(2)});
    assert.deepEqual(live.getSnapshot(),[]);
  }
  pending.resolve(()=>releases++);
  await pending.promise;
  assert.equal(releases,4);
  const again=createLiveDanmaku("A","2");
  let deliver;
  const close=again.connect(async handler=>{deliver=handler;return ()=>{}});
  again.setHistoryEnabled(true);
  deliver({roomId:"A",viewGeneration:"1",messages:batch(12)});
  assert.equal(again.getSnapshot().length,0);
  close();
});

test("分列开关和单路开关分别记忆，只有布局退出时清除分列，不丢失底色偏好",async t=>{
  const original=Object.getOwnPropertyDescriptor(globalThis,"window");
  const map=new Map();
  Object.defineProperty(globalThis,"window",{configurable:true,value:{localStorage:{
    getItem:k=>map.get(k)??null,setItem:(k,v)=>map.set(k,v),removeItem:k=>map.delete(k),
  }}});
  t.after(()=>{if(original)Object.defineProperty(globalThis,"window",original);else delete globalThis.window});
  const fresh=async key=>(await import("../src/lib/watchPrefs.ts?column="+key)).useWatchPrefs.getState();
  map.set("omnirec.watch",JSON.stringify({state:{compact:false,danmakuList:true},version:0}));
  const originalPrefs=await fresh(1);
  assert.equal(originalPrefs.columnChat,false);
  assert.equal(originalPrefs.chatContrast,"standard");
  originalPrefs.applyCellCount(2);
  originalPrefs.setColumnChat(true);
  originalPrefs.setChatContrast("strong");
  for(const n of [3,4,3,2])originalPrefs.applyCellCount(n);
  const restored=await fresh(2);
  assert.equal(restored.columnChat,true);
  assert.equal(restored.danmakuList,false);
  restored.applyCellCount(1);
  const back=await fresh(3);
  assert.equal(back.columnChat,false);
  assert.equal(back.danmakuList,false);
  assert.equal(back.chatContrast,"strong");
  assert.equal(back.compact,false);
  back.setColumnChat(true);
  back.applyCellCount(0);
  assert.equal((await fresh(4)).columnChat,false);
});
