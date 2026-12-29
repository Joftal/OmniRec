import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import {
  formatTaskMessage,
  localizeTaskMessage,
} from "../src/features/tasks/taskEventText.ts";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));
const taskListSource = read("../src/features/tasks/TaskListRows.tsx");
const tasksSource = [
  read("../src/features/tasks/TasksPage.tsx"),
  read("../src/features/tasks/TaskPresentation.tsx"),
  read("../src/features/tasks/TaskDetailDrawer.tsx"),
  read("../src/features/tasks/TaskEventSearchDialog.tsx"),
  taskListSource,
].join("\n");
const helperSource = read("../src/features/tasks/taskEventText.ts");

const CJK = /[\u3000-\u303f\u3400-\u9fff\uff00-\uffef]/;

function lookup(dict, key) {
  return key.split(".").reduce((value, part) => value?.[part], dict);
}

function translator(dict) {
  return (key, params = {}) => {
    const template = lookup(dict, key);
    assert.equal(typeof template, "string", `missing translation key ${key}`);
    return template.replace(/\{\{(\w+)\}\}/g, (_, name) => {
      assert.ok(name in params, `missing interpolation parameter ${name} for ${key}`);
      return String(params[name]);
    });
  };
}

const tZh = translator(zh);
const tEn = translator(en);

test("SOOP size and authorization notices keep the part and byte counts", () => {
  for (const [lang, t] of [["zh-CN", tZh], ["en-US", tEn]]) {
    const size = localizeTaskMessage("SOOP 分片超出目标 2 67108864 64000000 69000000",t,lang);
    for (const count of ["2", "67,108,864", "64,000,000", "69,000,000"]) assert.ok(size.includes(count));
    assert.equal(localizeTaskMessage("SOOP 授权已变更，已在同场另起分片", t, lang), t("tasks.repair.soopIdentity"));
  }
});

test("SOOP clock reviews preserve part indices and signed PTS evidence in both languages", () => {
  const mark = "part0004 → part0005 (PTS +2033 ms)";
  const original = "SOOP 分片时间待核实，已保留可用原片。位置：" + mark;
  assert.equal(localizeTaskMessage(original, tZh, "zh-CN"), original);
  assert.equal(localizeTaskMessage(original, tEn, "en-US"), tEn("tasks.repair.soopClock", {locations: mark}));
});

function flattenKeys(value, prefix = "", out = new Set()) {
  for (const [key, child] of Object.entries(value)) {
    const next = prefix ? `${prefix}.${key}` : key;
    if (child && typeof child === "object" && !Array.isArray(child)) flattenKeys(child, next, out);
    else out.add(next);
  }
  return out;
}

const SENTENCE_PARTS = [
  { text: (n) => `已修复 ${n} 处重复画面和声音，保留原画质。`, count: 1 },
  { text: (n) => `有 ${n} 处因弹幕时间无法确认，保留了重复内容。`, count: 2 },
  { text: (n) => `有 ${n} 处无法安全修复，保留了重复内容。`, count: 3 },
  { text: () => "部分分片未能完成检查，已保留原内容。", count: null },
  { text: () => "自动修复未完成，部分画面和声音可能重复。", count: null },
  { text: () => "续录去重未完成，断流附近可能出现重复画面和声音。", count: null },
];

function buildMessage(selected) {
  return (
    "录像已保存。" +
    selected
      .map((index) => {
        const part = SENTENCE_PARTS[index];
        return part.count == null ? part.text() : part.text(part.count);
      })
      .join("")
  );
}

test("291 stage labels and i18n keys exist in both locales", () => {
  assert.equal(zh.tasks.stageInternalRepair, "录像修复");
  assert.equal(en.tasks.stageInternalRepair, "Recording repair");
  assert.equal(zh.tasks.stageCheckingMedia, "检查录像");
  assert.equal(en.tasks.stageCheckingMedia, "Checking recording");

  assert.match(tasksSource, /internal_repair:\s*"tasks\.stageInternalRepair"/);
  assert.match(tasksSource, /checking_media:\s*"tasks\.stageCheckingMedia"/);
  assert.match(tasksSource, /stageLabel\(t, hit\.stage\)/);

  // check-i18n 在 CI 里还会检查源码调用点；这里补一份不依赖 vite 的文案对账。
  const zhKeys = flattenKeys(zh);
  const enKeys = flattenKeys(en);
  assert.deepEqual([...zhKeys].sort(), [...enKeys].sort());
  const repairKeys = [
    "saved",
    "fixedOne",
    "fixedMany",
    "danmakuOne",
    "danmakuMany",
    "unsafeOne",
    "unsafeMany",
    "partialCheck",
    "autoIncomplete",
    "resumeIncomplete",
    "checkingProgress",
    "location",
  ];
  for (const key of repairKeys) {
    assert.equal(typeof zh.tasks.repair[key], "string", `zh missing tasks.repair.${key}`);
    assert.equal(typeof en.tasks.repair[key], "string", `en missing tasks.repair.${key}`);
    assert.ok(zh.tasks.repair[key].length > 0);
    assert.ok(en.tasks.repair[key].length > 0);
    assert.doesNotMatch(en.tasks.repair[key], CJK, `English copy leaks Chinese: ${key}`);
  }
  // 检查不完整时不能写成“未发现重复”。
  for (const dict of [zh.tasks.repair, en.tasks.repair]) {
    for (const value of Object.values(dict)) {
      assert.doesNotMatch(String(value), /未发现重复|没有重复|no duplicat/i);
    }
  }
});

test("291 repair sentences localize in every optional combination", () => {
  for (let mask = 1; mask < 1 << SENTENCE_PARTS.length; mask++) {
    const selected = SENTENCE_PARTS.map((_, index) => index).filter((index) => mask & (1 << index));
    const message = buildMessage(selected);

    const zhDisplay = formatTaskMessage(message, tZh, "zh-CN");
    assert.equal(zhDisplay?.kind, "repair");
    assert.equal(zhDisplay?.text, message, `zh must keep the canonical literal: ${message}`);
    assert.deepEqual(zhDisplay?.lines, [message]);
    assert.equal(zhDisplay?.location, null);

    const enDisplay = formatTaskMessage(message, tEn, "en-US");
    assert.equal(enDisplay?.kind, "repair");
    assert.equal(enDisplay?.lines.length, 1);
    assert.equal(enDisplay?.text, enDisplay?.lines[0]);
    assert.equal(enDisplay?.location, null);
    assert.ok(enDisplay?.text.startsWith("Recording saved."), enDisplay?.text);
    assert.doesNotMatch(enDisplay?.text ?? "", CJK, `English copy leaks Chinese: ${enDisplay?.text}`);
    assert.match(enDisplay?.text ?? "", /\.$/, "English result should end with a period");

    for (const index of selected) {
      const count = SENTENCE_PARTS[index].count;
      if (count != null) assert.ok(enDisplay?.text.includes(` ${count} `), `count ${count} missing`);
    }
  }
});

test("291 full repair result reads naturally in English and Chinese", () => {
  const message = buildMessage([0, 1, 2, 3, 4, 5]);
  assert.equal(
    message,
    "录像已保存。已修复 1 处重复画面和声音，保留原画质。有 2 处因弹幕时间无法确认，保留了重复内容。有 3 处无法安全修复，保留了重复内容。部分分片未能完成检查，已保留原内容。自动修复未完成，部分画面和声音可能重复。续录去重未完成，断流附近可能出现重复画面和声音。",
  );
  assert.equal(localizeTaskMessage(message, tZh, "zh-CN"), message);
  assert.equal(
    localizeTaskMessage(message, tEn, "en-US"),
    "Recording saved. Repaired 1 duplicated video and audio section, keeping the original quality. 2 sections were kept duplicated because the danmaku timing could not be confirmed. 3 sections could not be safely repaired, so the duplicated content was kept. Some segments could not be fully checked; the original content was kept. Automatic repair did not complete; some video and audio may be duplicated. Stream-recovery deduplication was incomplete; repeated video and audio may appear around reconnects.",
  );

  // 单句与设计文档示例。
  assert.equal(
    localizeTaskMessage("录像已保存。已修复 1 处重复画面和声音，保留原画质。", tEn, "en-US"),
    "Recording saved. Repaired 1 duplicated video and audio section, keeping the original quality.",
  );
  assert.equal(
    localizeTaskMessage("录像已保存。有 1 处因弹幕时间无法确认，保留了重复内容。", tEn, "en-US"),
    "Recording saved. 1 section was kept duplicated because the danmaku timing could not be confirmed.",
  );
  assert.equal(
    localizeTaskMessage("录像已保存。有 1 处无法安全修复，保留了重复内容。", tEn, "en-US"),
    "Recording saved. 1 section could not be safely repaired, so the duplicated content was kept.",
  );
  assert.equal(
    localizeTaskMessage("录像已保存。部分分片未能完成检查，已保留原内容。", tEn, "en-US"),
    "Recording saved. Some segments could not be fully checked; the original content was kept.",
  );
  assert.equal(
    localizeTaskMessage(
      "录像已保存。自动修复未完成，部分画面和声音可能重复。续录去重未完成，断流附近可能出现重复画面和声音。",
      tEn,
      "en-US",
    ),
    "Recording saved. Automatic repair did not complete; some video and audio may be duplicated. Stream-recovery deduplication was incomplete; repeated video and audio may appear around reconnects.",
  );

  // 两种语言下都兼容旧续录回退提示，英文与后端已有译文保持一致。
  assert.equal(
    localizeTaskMessage(
      "录像已保存。续录去重未完成，断流附近可能出现重复画面和声音。",
      tEn,
      "en-US",
    ),
    "Recording saved. Stream-recovery deduplication was incomplete; repeated video and audio may appear around reconnects.",
  );

  // 多位数不丢精度，也不误用单数。
  assert.match(
    localizeTaskMessage("录像已保存。已修复 12 处重复画面和声音，保留原画质。", tEn, "en-US"),
    /Repaired 12 duplicated video and audio sections/,
  );
});

test("291 location suffix stays plain text and is split onto its own display line", () => {
  const message =
    "录像已保存。已修复 1 处重复画面和声音，保留原画质。有 1 处因弹幕时间无法确认，保留了重复内容。位置：clip-1 00:30、clip-2 04:31";

  const zhDisplay = formatTaskMessage(message, tZh, "zh-CN");
  assert.equal(zhDisplay?.kind, "repair");
  assert.equal(zhDisplay?.text, message);
  assert.deepEqual(zhDisplay?.lines, [
    "录像已保存。已修复 1 处重复画面和声音，保留原画质。有 1 处因弹幕时间无法确认，保留了重复内容。",
    "位置：clip-1 00:30、clip-2 04:31",
  ]);
  assert.equal(zhDisplay?.location, "位置：clip-1 00:30、clip-2 04:31");

  const enDisplay = formatTaskMessage(message, tEn, "en-US");
  assert.equal(enDisplay?.kind, "repair");
  assert.equal(
    enDisplay?.lines[0],
    "Recording saved. Repaired 1 duplicated video and audio section, keeping the original quality. 1 section was kept duplicated because the danmaku timing could not be confirmed.",
  );
  assert.equal(enDisplay?.lines[1], "Location: clip-1 00:30, clip-2 04:31");
  assert.equal(enDisplay?.text, `${enDisplay?.lines[0]} ${enDisplay?.lines[1]}`);
  assert.equal(enDisplay?.location, "Location: clip-1 00:30, clip-2 04:31");
  assert.doesNotMatch(enDisplay?.text ?? "", CJK);

  // 单个位置不出现多余分隔符；文件名保持原样（用户文件名不是界面文案）。
  const singleEn = formatTaskMessage("录像已保存。位置：片段 00:30", tEn, "en-US");
  assert.deepEqual(singleEn?.lines, ["Recording saved.", "Location: 片段 00:30"]);

  // 句间出现未约定的额外内容时不半翻译，完整保留原消息。
  const extra = formatTaskMessage(
    "录像已保存。已修复 1 处重复画面和声音，保留原画质。未来才有的新句子。",
    tEn,
    "en-US",
  );
  assert.equal(extra?.kind, "plain");
  assert.equal(extra?.text, "录像已保存。已修复 1 处重复画面和声音，保留原画质。未来才有的新句子。");
  assert.deepEqual(extra?.lines, [extra?.text]);
});

test("291 live checking progress localizes with changing segment numbers", () => {
  const zhDisplay = formatTaskMessage("正在检查录像，第 4 / 12 个分片", tZh, "zh-CN");
  assert.equal(zhDisplay?.kind, "progress");
  assert.equal(zhDisplay?.text, "正在检查录像，第 4 / 12 个分片");
  assert.deepEqual(zhDisplay?.lines, ["正在检查录像，第 4 / 12 个分片"]);
  assert.equal(zhDisplay?.location, null);

  const enDisplay = formatTaskMessage("正在检查录像，第 4 / 12 个分片", tEn, "en-US");
  assert.equal(enDisplay?.kind, "progress");
  assert.equal(enDisplay?.text, "Checking recording, segment 4 of 12");
  assert.deepEqual(enDisplay?.lines, ["Checking recording, segment 4 of 12"]);
  assert.doesNotMatch(enDisplay?.text ?? "", CJK);

  assert.equal(
    localizeTaskMessage("正在检查录像，第 105 / 240 个分片", tEn, "en-US"),
    "Checking recording, segment 105 of 240",
  );
  assert.equal(
    localizeTaskMessage("正在检查录像，第4/12个分片", tEn, "en-US"),
    "Checking recording, segment 4 of 12",
  );

  // 只匹配完整进度句；其他消息或已翻译文本原样保留。
  for (const message of [
    "正在检查录像",
    "正在检查录像，第 4 / 12 个分片。",
    "正在检查录像，第 4 个分片",
    "Checking recording, segment 4 of 12",
  ]) {
    const display = formatTaskMessage(message, tEn, "en-US");
    assert.equal(display?.kind, "plain", message);
    assert.equal(display?.text, message);
  }
});

test("291 legacy or malformed messages pass through untouched", () => {
  const legacy = [
    "录像尚未合并，原始分片已保留。",
    "部分录像已保存，剩余片段尚未合并。原始分片已保留。",
    "录像尚未合并，原始分片缺失或不可读。",
    "ffmpeg failed: permission denied",
    "录像已保存。",
    "录像已保存。位置：",
    "录像已保存。位置：   ",
    "录像已保存。已修复 1 处重复画面和声音，保留原画质。已修复 1 处重复画面和声音，保留原画质。",
    "录像已保存。已修复 1 处重复的画面和声音，保留原画质。",
    "Recording saved. Repaired 1 duplicated video and audio section, keeping the original quality.",
  ];
  for (const message of legacy) {
    for (const [t, lang] of [
      [tZh, "zh-CN"],
      [tEn, "en-US"],
    ]) {
      const display = formatTaskMessage(message, t, lang);
      assert.equal(display?.kind, "plain", `${lang}: ${message}`);
      assert.equal(display?.text, message, `${lang}: ${message}`);
      assert.deepEqual(display?.lines, [message]);
      assert.equal(display?.location, null);
    }
  }

  assert.equal(formatTaskMessage(null, tEn, "en-US"), null);
  assert.equal(formatTaskMessage(undefined, tEn, "en-US"), null);
  assert.equal(localizeTaskMessage(null, tEn, "en-US"), null);
  assert.equal(formatTaskMessage("", tEn, "en-US")?.text, "");
  assert.equal(localizeTaskMessage("", tEn, "en-US"), "");

  // 前后空白不影响已匹配的标准消息；中文展示还原为标准句。
  const padded = "  录像已保存。已修复 1 处重复画面和声音，保留原画质。 ";
  assert.equal(localizeTaskMessage(padded, tZh, "zh-CN"), "录像已保存。已修复 1 处重复画面和声音，保留原画质。");
  assert.equal(
    localizeTaskMessage(padded, tEn, "en-US"),
    "Recording saved. Repaired 1 duplicated video and audio section, keeping the original quality.",
  );
});

test("291 result text is never treated as HTML", () => {
  const message =
    "录像已保存。已修复 1 处重复画面和声音，保留原画质。位置：<img src=x onerror=alert(1)> 00:30、<script>alert(1)</script> 04:31";
  const enDisplay = formatTaskMessage(message, tEn, "en-US");
  assert.equal(enDisplay?.kind, "repair");
  assert.equal(
    enDisplay?.lines[1],
    "Location: <img src=x onerror=alert(1)> 00:30, <script>alert(1)</script> 04:31",
  );
  assert.ok(enDisplay?.text.includes("<img src=x onerror=alert(1)>"));
  assert.ok(enDisplay?.text.includes("<script>alert(1)</script>"));
  const zhDisplay = formatTaskMessage(message, tZh, "zh-CN");
  assert.ok(zhDisplay?.lines[1].includes("<img src=x onerror=alert(1)>"));

  assert.doesNotMatch(helperSource, /innerHTML|dangerouslySetInnerHTML|DOMParser/);
  assert.doesNotMatch(tasksSource, /dangerouslySetInnerHTML/);
});

test("291 task detail and event search render localized, wrapped messages", () => {
  assert.match(tasksSource, /from "\.\/taskEventText"/);
  assert.match(tasksSource, /whitespace-pre-line break-words/);

  // 运行中任务列表：实时进度消息也要本地化。
  assert.match(taskListSource, /localizedTaskText\(t, language, task\?\.message\)/);
  assert.match(taskListSource, /localizedTaskText\(t, language, task\?\.detail\)/);

  // 详情时间线、阶段详情、任务列表与搜索命中都经过统一格式化。
  assert.match(tasksSource, /message=\{stage\.detail\}/);
  assert.match(tasksSource, /message=\{event\.message\}/);
  assert.match(tasksSource, /message=\{task\.message \|\| task\.detail\}/);
  assert.match(tasksSource, /formatTaskMessage\(\s*hit\.message/);
  assert.match(tasksSource, /title=\{hitTitle\}/);
  assert.match(tasksSource, /failure \? \([\s\S]*?message \? \(\s*message\.lines\.map/);
  assert.doesNotMatch(tasksSource, /mt-0\.5 truncate text-caption text-ink-soft/);
  assert.doesNotMatch(tasksSource, /mt-0\.5 break-all text-meta leading-4 text-muted">\{event\.message\}/);
  assert.doesNotMatch(tasksSource, /truncate">\{task\.message \|\| task\.detail/);

  // 搜索结果的阶段/状态仍走同一套映射，重复时去重不显示“失败 · 失败”。
  assert.match(tasksSource, /stageText === stateText \? stateText : `\$\{stageText\} · \$\{stateText\}`/);
});

test("304 five new retained and unverified sentences localize with exact parity and singular/plural", () => {
  const newKeys = [
    "danmakuUnverifiedOne",
    "danmakuUnverifiedMany",
    "retainedChatOne",
    "retainedChatMany",
    "retainedOverlapOne",
    "retainedOverlapMany",
    "retainedCutOne",
    "retainedCutMany",
    "retainedUnclassifiedOne",
    "retainedUnclassifiedMany",
  ];
  for (const key of newKeys) {
    assert.equal(typeof zh.tasks.repair[key], "string", `zh missing tasks.repair.${key}`);
    assert.equal(typeof en.tasks.repair[key], "string", `en missing tasks.repair.${key}`);
    assert.doesNotMatch(en.tasks.repair[key], CJK, `English copy leaks Chinese: ${key}`);
  }

  // 与 src-tauri/src/i18n.rs 五条新句英文措辞保持一致。
  const cases = [
    [
      "录像已保存。有 1 处未能核对弹幕归档，保留了重复内容。",
      "Recording saved. 1 section could not verify the danmaku archive, so the duplicated content was kept.",
    ],
    [
      "录像已保存。有 2 处未能核对弹幕归档，保留了重复内容。",
      "Recording saved. 2 sections could not verify the danmaku archive, so the duplicated content was kept.",
    ],
    [
      "录像已保存。因保留独有弹幕，1 处重复内容未裁剪，回放时可能重复。",
      "Recording saved. Kept 1 duplicate section to preserve unique danmaku; playback may repeat.",
    ],
    [
      "录像已保存。因保留独有弹幕，01 处重复内容未裁剪，回放时可能重复。",
      "Recording saved. Kept 01 duplicate section to preserve unique danmaku; playback may repeat.",
    ],
    [
      "录像已保存。因保留独有弹幕，3 处重复内容未裁剪，回放时可能重复。",
      "Recording saved. Kept 3 duplicate sections to preserve unique danmaku; playback may repeat.",
    ],
    [
      "录像已保存。1 处交界无法确认是否重复，已保留全部内容。",
      "Recording saved. 1 transition could not be confirmed as duplicate; all content was kept.",
    ],
    [
      "录像已保存。2 处交界无法确认是否重复，已保留全部内容。",
      "Recording saved. 2 transitions could not be confirmed as duplicate; all content was kept.",
    ],
    [
      "录像已保存。1 处无法确认安全切点，已保留全部内容。",
      "Recording saved. 1 transition had no confirmed safe cut point; all content was kept.",
    ],
    [
      "录像已保存。12 处无法确认安全切点，已保留全部内容。",
      "Recording saved. 12 transitions had no confirmed safe cut point; all content was kept.",
    ],
    [
      "录像已保存。有 1 处交界无法安全去重，已保留全部内容，回放时可能重复。",
      "Recording saved. Kept 1 transition in full because trimming was unsafe. Some content may repeat during playback.",
    ],
    [
      "录像已保存。有 4 处交界无法安全去重，已保留全部内容，回放时可能重复。",
      "Recording saved. Kept 4 transitions in full because trimming was unsafe. Some content may repeat during playback.",
    ],
  ];
  for (const [source, expectedEn] of cases) {
    assert.equal(localizeTaskMessage(source, tZh, "zh-CN"), source);
    assert.equal(localizeTaskMessage(source, tEn, "en-US"), expectedEn);
    assert.equal(localizeTaskMessage(source, tZh, "zh-CN"), source);
  }

  // 全部 11 句组合 + 位置行。
  const combined =
    "录像已保存。" +
    "已修复 1 处重复画面和声音，保留原画质。" +
    "有 2 处因弹幕时间无法确认，保留了重复内容。" +
    "有 1 处未能核对弹幕归档，保留了重复内容。" +
    "有 3 处无法安全修复，保留了重复内容。" +
    "部分分片未能完成检查，已保留原内容。" +
    "自动修复未完成，部分画面和声音可能重复。" +
    "因保留独有弹幕，3 处重复内容未裁剪，回放时可能重复。" +
    "2 处交界无法确认是否重复，已保留全部内容。" +
    "1 处无法确认安全切点，已保留全部内容。" +
    "有 4 处交界无法安全去重，已保留全部内容，回放时可能重复。" +
    "续录去重未完成，断流附近可能出现重复画面和声音。" +
    "位置：录像 00:30、录像 04:31";
  const enDisplay = formatTaskMessage(combined, tEn, "en-US");
  assert.equal(enDisplay?.kind, "repair");
  assert.equal(enDisplay?.lines.length, 2);
  assert.equal(
    enDisplay?.lines[0],
    "Recording saved. Repaired 1 duplicated video and audio section, keeping the original quality. 2 sections were kept duplicated because the danmaku timing could not be confirmed. 1 section could not verify the danmaku archive, so the duplicated content was kept. 3 sections could not be safely repaired, so the duplicated content was kept. Some segments could not be fully checked; the original content was kept. Automatic repair did not complete; some video and audio may be duplicated. Kept 3 duplicate sections to preserve unique danmaku; playback may repeat. 2 transitions could not be confirmed as duplicate; all content was kept. 1 transition had no confirmed safe cut point; all content was kept. Kept 4 transitions in full because trimming was unsafe. Some content may repeat during playback. Stream-recovery deduplication was incomplete; repeated video and audio may appear around reconnects.",
  );
  assert.equal(enDisplay?.lines[1], "Location: 录像 00:30, 录像 04:31");

  // 含未知新句时拒绝半翻译，原样返回。
  const unknown = "录像已保存。因保留独有弹幕，1 处重复内容未裁剪，回放时可能重复。未知新句。";
  const unknownDisplay = formatTaskMessage(unknown, tEn, "en-US");
  assert.equal(unknownDisplay?.kind, "plain");
  assert.equal(unknownDisplay?.text, unknown);
});
