import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { listGift, listSuperChat } from "../src/features/watch/danmakuListText.ts";
import { matchPieces } from "../src/features/media/replayChat.ts";

test("四平台礼物、上舰和旧录像只拆最末数量，保留名称和原文位置", () => {
  for (const [content, name, count, verb, suffix] of [
    ["赠送 辣条 × 3", "辣条", "3", "赠送", "× 3"],
    ["开通了 舰长 × 12", "舰长", "12", "开通了", "× 12"],
    ["赠送 小心心 × 6", "小心心", "6", "赠送", "× 6"],
    ["赠送 礼物 #9988 × 3", "礼物 #9988", "3", "赠送", "× 3"],
    ["粉丝荧光棒 x405", "粉丝荧光棒", "405", "", "x405"],
    ["酬勤 Lv3 x99", "酬勤 Lv3", "99", "", "x99"],
    ["梦幻星光音乐盒 x520", "梦幻星光音乐盒", "520", "", "x520"],
    ["赠送 520 × 100 纪念版 ×3 ", "520 × 100 纪念版", "3", "赠送", "×3"],
    ["星星✨ X1234567890123456789", "星星✨", "1234567890123456789", "", "X1234567890123456789"],
  ]) {
    const parts = listGift(content);
    assert.equal(parts.name, name);
    assert.equal(parts.count, count);
    assert.equal(content.slice(0, parts.verbLength), verb);
    assert.equal(content.slice(parts.nameStart, parts.nameStart + name.length), name);
    assert.equal(content.slice(parts.countStart, parts.countStart + parts.countLength), suffix);
  }
});

test("异常格式保留原文，不把礼物名称里的字母、数量单位或单独动词当作数量", () => {
  for (const text of ["", "赠送", "开通了 × 1", "赠送  × 2", " x42", "礼物 #1000", "礼盒x3", "心心 x3 个", "灯牌 × -1"]) {
    assert.equal(listGift(text), null, text);
  }
});

test("SC 金额和档位只读结构化信息，正文中的金额不影响分档", () => {
  for (const [price, tier] of [[1, 0.01], [14, 14], [30, 14], [35, 35], [50, 35], [70, 70],
    [100, 70], [140, 140], [200, 140], [350, 350], [500, 350], [700, 700], [1000, 700]]) {
    const message = "感谢！[999 元] 是歌词";
    const prefix = "[" + price + " 元]";
    const row = Object.freeze({ content: prefix + " " + message, superChat: Object.freeze({ price, message }) });
    const card = listSuperChat(row);
    assert.equal(card.tier, tier);
    assert.equal(card.amount, price);
    assert.equal(card.body, message);
    assert.equal(row.content.slice(0, card.prefixLength), prefix);
    assert.equal(row.content.slice(card.bodyStart), message);
  }
});

test("无金额的超级弹幕和旧录像保持中性色与全文，空正文不重复展示已确认金额", () => {
  const content = "[100 元] 这是原文";
  for (const superChat of [null, ...[NaN, 0, -1, Infinity, "100"].map(price => ({ price, message: "" }))]) {
    const card = listSuperChat({ content, superChat });
    assert.equal(card.amount, null);
    assert.equal(card.tier, "unknown");
    assert.equal(card.body, content);
  }
  const superChat = { price: 100, message: "" };
  assert.equal(listSuperChat({ content: "[100 元] ", superChat }).body, "");
  assert.equal(listSuperChat({ content, superChat }).body, "这是原文");
  assert.equal(listSuperChat({ content: "[30 元] 是歌词", superChat }).body, "[30 元] 是歌词");
});

test("搜索命中原文时跨动词、礼物名、连送数量分别高亮，兼容英文动词和旧数量写法", () => {
  function highlight(content, word) {
    const p = listGift(content);
    const mark = (text, start, length) => matchPieces(text, word, { content, start, length }).filter((_, i) => i % 2);
    return [mark("sent", 0, p.verbLength), mark(p.name, p.nameStart, p.name.length),
      mark("× " + p.count, p.countStart, p.countLength)];
  }
  assert.deepEqual(highlight("赠送 辣条 × 3", "赠送 辣"), [["sent"], ["辣"], []]);
  assert.deepEqual(highlight("赠送 小花花 × 66", "花花 × 66"), [[], ["花花"], ["× 66"]]);
  assert.deepEqual(highlight("粉丝荧光棒 x405", "X405"), [[], [], ["× 405"]]);
  assert.deepEqual(highlight("粉丝荧光棒 x405", "sent"), [[], [], []]);
  assert.deepEqual(highlight("赠送 A.a.A × 1", "a"), [[], ["A","a","A"], []]);
});

test("SC 搜索可命中原文金额和跨价格前缀的正文，重复金额只标亮实际命中处", () => {
  const content = "[100 元] 加油 100 分！";
  const p = listSuperChat({ content, superChat: { price: 100, message: "加油 100 分！" } });
  const amount = word => matchPieces("¥100", word, { content, start: 0, length: p.prefixLength });
  const body = word => matchPieces(p.body, word, { content, start: p.bodyStart, length: p.body.length });
  for (const query of ["¥100", "￥100", "100 元"]) {
    assert.deepEqual(amount(query), ["", "¥100", ""]);
    assert.deepEqual(body(query), [p.body]);
  }
  assert.deepEqual(amount("元"), ["", "¥100", ""]);
  assert.deepEqual(body("元"), [p.body]);
  assert.deepEqual(amount("100 分"), ["¥100"]);
  assert.deepEqual(body("100 分"), ["加油 ", "100 分", "！"]);
  assert.deepEqual(amount("元] 加"), ["", "¥100", ""]);
  assert.deepEqual(body("元] 加"), ["", "加", "油 100 分！"]);
});

test("SC 标记只对完整关键词高亮，无金额前缀的结构化卡片也按显示金额高亮", () => {
  for (const query of ["SC", "sC", "sc"]) {
    assert.deepEqual(matchPieces("SC", query, "sc"), ["", "SC", ""]);
  }
  assert.deepEqual(matchPieces("SC", "s", "sc"), ["SC"]);
  assert.deepEqual(matchPieces("普通聊天也有 SC 字样", "sc"), ["普通聊天也有 ", "SC", " 字样"]);
  const source = { content: "加油", start: 0, length: 0 };
  assert.deepEqual(matchPieces("¥100", "￥100", source), ["", "¥100", ""]);
  assert.deepEqual(matchPieces("¥100", "200", source), ["¥100"]);
  const content = "¥100 是歌词";
  assert.deepEqual(matchPieces(content, "歌词", { content, start: 0, length: content.length }), ["¥100 是", "歌词", ""]);
});

test("直播和回放共用 SC 分档背景，左侧不加彩线", () => {
  const css = readFileSync(new URL("../src/features/watch/danmaku-list.css", import.meta.url), "utf8");
  for (const min of [0.01, 14, 35, 70, 140, 350, 700]) assert.ok(css.includes('.dm-sc[data-tier="' + min + '"]'));
  assert.doesNotMatch(css, /\.dm-sc[^{}]*(?:::?before|::?after)|border-(?:left|inline-start)|box-shadow|linear-gradient/);
});
