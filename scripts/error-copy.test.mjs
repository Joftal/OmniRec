import assert from "node:assert/strict";
import fs from "node:fs";
import { after, before, test } from "node:test";
import { createElement as h } from "react";
import { renderToStaticMarkup as render } from "react-dom/server";
import { I18nextProvider } from "react-i18next";
import { createServer } from "vite";
import {
  describeError,
  sanitizeDisplayText,
  sanitizeErrorSummary,
} from "../src/lib/describeError.ts";
import { formatAppNotice } from "../src/lib/appNoticeFormat.ts";
import { formatPlaybackError, formatViewFailure } from "../src/features/watch/playbackErrorText.ts";
import { stageTimeline } from "../src/features/tasks/stageTimeline.ts";
import { formatTaskActionError, formatTaskFailureDisplay } from "../src/features/tasks/taskEventText.ts";
import {
  incidentDetailParts,
  incidentDetailText,
  prepareIncidentDisplays,
  taskActionCopy,
} from "../src/features/tasks/taskListLogic.ts";

const zh = JSON.parse(fs.readFileSync(new URL("../src/i18n/zh-CN.json", import.meta.url), "utf8"));
const en = JSON.parse(fs.readFileSync(new URL("../src/i18n/en-US.json", import.meta.url), "utf8"));
const CJK_RE = /[\u4e00-\u9fff]/;

function makeT(dict) {
  return (key, params) => {
    const raw = key.split(".").reduce((acc, part) => (acc && typeof acc === "object" ? acc[part] : undefined), dict);
    if (typeof raw !== "string") return key;
    if (!params) return raw;
    return raw.replace(/\{\{(\w+)\}\}/g, (_match, name) => String(params[name] ?? ""));
  };
}

const tZh = makeT(zh);
const tEn = makeT(en);

let server;
const storage = Object.getOwnPropertyDescriptor(globalThis, "localStorage");

before(async () => {
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: { getItem: () => "zh-CN" },
  });
  server = await createServer({
    configFile: false,
    appType: "custom",
    // SSR 没有 document.body，直接渲染抽屉内容。监控诊断仅在测试中独立挂载。
    plugins: [{
      name: "render-diagnostic-surfaces",
      enforce: "pre",
      transform(code, id) {
        if (id.endsWith("/TaskDetailDrawer.tsx")) {
          return code.replace("return createPortal(", "return (").replace(/,\s*document\.body,\s*\);/, ");");
        }
        if (id.endsWith("/AccountSection.tsx")) return code + "\nexport { needsAttention };";
        if (id.endsWith("/MonitorPage.tsx")) return code + "\nexport { MonitorDiagnostics, MonitorDiagnosticRows };";
      },
    }],
    server: { middlewareMode: true, hmr: false, watch: null },
    optimizeDeps: { noDiscovery: true },
    oxc: { jsx: { runtime: "automatic" } },
  });
});

after(async () => {
  if (storage) Object.defineProperty(globalThis, "localStorage", storage);
  else delete globalThis.localStorage;
  await server?.close();
});

test("sanitizeDisplayText 与 describeError 脱敏凭据/堆栈并翻译通用系统与数据库错误", () => {
  const input = [
    "请求失败 missing https://user:pw123@live.example.com/stream.flv?room_id=12345&author=alice&design=dark&signal=1&SESSDATA=sec1&sign=sig9&x-amz-signature=aws9#top",
    "Cookie: SESSDATA=abc123; bili_jct=def456",
    "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.secret",
    "Token header Bearer eyJstandalone.secret",
    "room_key=keep_me sign-in token=xyz987 passwd=secret",
    "    at fetchStream (/app/src/live.ts:42:10)",
    "    at async main (/app/src/main.ts:10:5)",
  ].join("\n");
  const out = sanitizeDisplayText(input);
  assert.doesNotMatch(out, /pw123|sec1|sig9|aws9|abc123|def456|eyJhbGciOiJIUzI1NiJ9|eyJstandalone|xyz987|=secret|fetchStream|live\.ts:42/);
  assert.match(out, /missing/);
  assert.match(out, /https:\/\/\*\*\*@live\.example\.com\/stream\.flv/);
  assert.match(out, /room_id=12345/);
  assert.match(out, /author=alice/);
  assert.match(out, /design=dark/);
  assert.match(out, /signal=1/);
  assert.match(out, /#top/);
  assert.match(out, /room_key=keep_me/);
  assert.match(out, /sign-in/);
  assert.match(out, /Cookie: \*\*\*/);
  assert.match(out, /Authorization: \*\*\*/);
  assert.match(out, /Bearer \*\*\*/);

  const rustOut = sanitizeDisplayText("thread panicked: disk missing\nstack backtrace:\n  0: std::panicking::begin_panic");
  assert.equal(rustOut, "thread panicked: disk missing");

  const err = new Error("Request failed with token=supersecret");
  err.stack = "Error: Request failed with token=supersecret\n    at secretFn (/private/path.js:1:2)";
  const summary = sanitizeErrorSummary(err);
  assert.doesNotMatch(summary, /supersecret|secretFn|path\.js/);
  assert.match(summary, /token=\*\*\*/);

  // 空 ffmpeg_failed 绝不能断言未安装 FFmpeg
  const emptyFfmpegZh = describeError({ code: "ffmpeg_failed", message: "" }, { lng: "zh-CN" });
  const emptyFfmpegEn = describeError({ code: "ffmpeg_failed", message: "" }, { lng: "en-US" });
  assert.doesNotMatch(emptyFfmpegZh, /未找到|安装/);
  assert.doesNotMatch(emptyFfmpegEn, /not found|install/i);
  assert.match(emptyFfmpegZh, /未返回具体原因/);
  assert.match(emptyFfmpegEn, /without a specific reason/i);

  // FFmpeg 缺失文案区分系统安装与设置指定路径
  assert.match(describeError({ code: "ffmpeg_missing", message: "missing" }, { lng: "zh-CN" }), /先在系统安装 FFmpeg，或在设置 → 存储中指定路径/);
  assert.match(describeError({ code: "ffmpeg_missing", message: "missing" }, { lng: "en-US" }), /Install FFmpeg on your system, or set its path in Settings → Storage/);

  // 通用 io / db / internal 错误提供清晰中文与英文建议
  assert.match(describeError({ code: "io", message: "io error: Permission denied" }, { lng: "zh-CN" }), /没有访问权限/);
  assert.match(describeError({ code: "io", message: "io error: No space left on device" }, { lng: "zh-CN" }), /磁盘空间不足/);
  assert.match(describeError({ code: "io", message: "io error: Read-only file system" }, { lng: "zh-CN" }), /只读/);
  assert.match(describeError({ code: "io", message: "io error: No such file or directory" }, { lng: "zh-CN" }), /找不到指定的文件或目录/);
  assert.match(describeError({ code: "db", message: "database error: database is locked" }, { lng: "zh-CN" }), /被占用/);
  assert.match(describeError({ code: "db", message: "database error: disk I/O error" }, { lng: "zh-CN" }), /稍后重试或重启应用/);
  assert.match(describeError({ code: "internal", message: "internal error: boom" }, { lng: "zh-CN" }), /请重试/);
  assert.match(describeError({ code: "db", message: "database error: database is locked" }, { lng: "en-US" }), /temporarily busy/i);
  assert.match(describeError({ code: "internal", message: "internal error: boom" }, { lng: "en-US" }), /restart the app/i);
  assert.match(
    describeError({ code: "ffmpeg_failed", message: "FFmpeg failed: No space left on device (os error 28)" }, { lng: "en-US" }),
    /Not enough disk space/i,
  );
  assert.doesNotMatch(
    describeError({ code: "ffmpeg_failed", message: "FFmpeg failed: No space left on device (os error 28)" }, { lng: "en-US" }),
    /install|FFmpeg was not found/i,
  );
  assert.match(
    describeError({ code: "ffmpeg_failed", message: "FFmpeg failed: Error opening input file: No such file or directory" }, { lng: "en-US" }),
    /not found/i,
  );
  assert.doesNotMatch(
    describeError({ code: "ffmpeg_failed", message: "FFmpeg failed: Error opening input file: No such file or directory" }, { lng: "en-US" }),
    /install|Settings → Storage/i,
  );
  // 跨平台 os error 编号不得前缀碰撞或跨平台误判
  assert.match(describeError({ code: "io", message: "io error: Broken pipe (os error 32)" }, { lng: "zh-CN" }), /管道提前断开/);
  assert.match(describeError({ code: "io", message: "io error: The process cannot access the file because it is being used by another process. (os error 32)" }, { lng: "zh-CN" }), /其他程序占用/);
  assert.match(describeError({ code: "io", message: "io error: Input/output error (os error 5)" }, { lng: "zh-CN" }), /读写设备或文件时出错/);
  assert.doesNotMatch(describeError({ code: "io", message: "io error: Input/output error (os error 5)" }, { lng: "zh-CN" }), /权限/);
  assert.match(describeError({ code: "io", message: "io error: Access is denied. (os error 5)" }, { lng: "en-US" }), /Permission denied/i);
  assert.doesNotMatch(describeError({ code: "io", message: "io error: os error 32" }, { lng: "zh-CN" }), /找不到/);
  assert.doesNotMatch(describeError({ code: "io", message: "io error: os error 5" }, { lng: "zh-CN" }), /权限/);
  assert.equal(describeError({ code: "io", message: "已经本地化的说明" }, { lng: "zh-CN" }), "已经本地化的说明");
});

test("formatTaskFailureDisplay 彻底消除噪声原文、矛盾提示、术语与抽屉自指", () => {
  const sample = "转封装失败：受控失败，等待重试";

  const zhRetry = formatTaskFailureDisplay(
    sample,
    { action: "retry_post", retryAllowed: true, hasRun: true, incidentCode: "task_failed", taskKind: "post", surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.equal(zhRetry.summary, "录像没能转换成目标格式");
  assert.equal(zhRetry.actionHint, "先确认原录像能否播放，再点击“重试后处理”");
  assert.equal(zhRetry.diagnostic, sample);
  assert.doesNotMatch(zhRetry.summary, /受控失败|等待重试|入口|落盘|登记单/);
  assert.doesNotMatch(zhRetry.fullText, /已保留原片|会自动重试|当前无重试入口/);

  const zhNoRetryOpenTask = formatTaskFailureDisplay(
    sample,
    { action: "open_task", retryAllowed: false, hasRun: true, incidentCode: "task_failed", taskKind: "post", surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.equal(zhNoRetryOpenTask.summary, "录像没能转换成目标格式");
  assert.equal(zhNoRetryOpenTask.actionHint, "点击“查看任务”核对文件和失败记录");
  assert.doesNotMatch(zhNoRetryOpenTask.fullText, /重试|入口/);

  const zhDrawer = formatTaskFailureDisplay(
    sample,
    { action: "open_task", retryAllowed: false, hasRun: false, taskKind: "post", surface: "drawer" },
    tZh,
    "zh-CN",
  );
  assert.equal(zhDrawer.summary, "录像没能转换成目标格式");
  assert.equal(zhDrawer.actionHint, "请核对下方失败记录与相关文件");
  assert.doesNotMatch(zhDrawer.actionHint ?? "", /详情|查看任务|入口/);

  const zhMediaCard = formatTaskFailureDisplay(
    sample,
    { action: "retry_post", retryAllowed: true, retryLabel: tZh("media.retry"), taskKind: "post", surface: "media" },
    tZh,
    "zh-CN",
  );
  assert.equal(zhMediaCard.actionHint, "先确认原录像能否播放，再点击“重试”");
  assert.doesNotMatch(zhMediaCard.actionHint ?? "", /重试后处理|详情|查看任务/);

  // 复现矛盾：不可重试时绝不可保留“（可重试）”
  const retryableParen = formatTaskFailureDisplay(
    "转封装失败：输出校验未通过（可重试）",
    { action: "open_task", retryAllowed: false, hasRun: true, taskKind: "post", surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.equal(retryableParen.summary, "录像没能转换成目标格式：生成的录像文件检查未通过");
  assert.doesNotMatch(retryableParen.fullText, /可重试|重试后处理|详情/);
  assert.match(retryableParen.actionHint ?? "", /查看任务/);

  // v1.png 实拍案例：中英混排和验收样本括号不进入主提示
  const zeroByte = formatTaskFailureDisplay(
    "Zero-byte source: post-processing failed (acceptance sample)",
    { action: "open_task", retryAllowed: false, hasRun: true, incidentCode: "task_failed", taskKind: "post", surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.equal(zeroByte.summary, "源录像文件是空的，无法继续处理");
  assert.equal(zeroByte.actionHint, "无需重试；点击“查看任务”核对文件和失败记录");
  assert.doesNotMatch(zeroByte.fullText, /Zero-byte|acceptance sample|入口/);

  const emptySample = formatTaskFailureDisplay(
    "空片段未产生有效媒体数据（验收样本）",
    { action: "open_room", retryAllowed: false, hasRun: true, incidentCode: "record_failed", surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.equal(emptySample.summary, "这次录制没有录到有效内容");
  assert.equal(emptySample.actionHint, "无需重试；点击“打开直播间”查看状态");
  assert.doesNotMatch(emptySample.fullText, /验收样本|未录到有效内容/);

  // taskKind 在无前缀消息中生效
  const kindBurn = formatTaskFailureDisplay("unknown error 500", { taskKind: "burn", retryAllowed: false, surface: "drawer" }, tZh, "zh-CN");
  assert.equal(kindBurn.summary, "弹幕烧录没有完成");
  assert.doesNotMatch(kindBurn.summary, /unknown error 500/);
  assert.equal(kindBurn.diagnostic, "unknown error 500");

  // 英文版同样不透传噪声或矛盾
  const enRetry = formatTaskFailureDisplay(
    "Remux failed: controlled failure (retryable)",
    { action: "retry_post", retryAllowed: true, hasRun: true, taskKind: "post", surface: "pending" },
    tEn,
    "en-US",
  );
  assert.equal(enRetry.summary, "Could not convert the recording to the target format");
  assert.equal(enRetry.actionHint, "Confirm the original recording plays normally, then click “Retry post-processing”");
  assert.doesNotMatch(enRetry.fullText, /controlled failure|retryable/i);

  const enNoRetry = formatTaskFailureDisplay(
    "Remux failed: output validation failed (retryable)",
    { action: "open_task", retryAllowed: false, hasRun: true, taskKind: "post", surface: "pending" },
    tEn,
    "en-US",
  );
  assert.doesNotMatch(enNoRetry.fullText, /retryable|Retry post-processing|Details/i);
  assert.match(enNoRetry.actionHint ?? "", /View task/);
});

test("formatTaskFailureDisplay 修正误导性推断与超时/无视频流/缺失路径边界", () => {
  // 1. libass 版本横幅 + Permission denied 绝不可说缺滤镜
  const libassPerm = formatTaskFailureDisplay(
    "libass version 0.17.2, Permission denied",
    { taskKind: "burn", retryAllowed: false, surface: "drawer" },
    tZh,
    "zh-CN",
  );
  assert.doesNotMatch(libassPerm.fullText, /缺少.*libass|安装带 libass/);
  assert.match(libassPerm.summary, /没有访问权限/);

  // 真正缺 libass 时才会提示，且不宣称设置页能安装 FFmpeg
  const realNoLibass = formatTaskFailureDisplay(
    "弹幕烧录失败：No such filter: 'ass'",
    { action: "retry_burn", retryAllowed: true, taskKind: "burn", surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.match(realNoLibass.summary, /缺少 ass\/libass 滤镜/);
  assert.match(realNoLibass.actionHint ?? "", /先在系统安装带 libass 的 FFmpeg，再到设置 → 存储指定路径/);

  // 2. 读取源媒体信息 Permission denied 不可说目录无写入权限
  const probePerm = formatTaskFailureDisplay(
    "读取源文件媒体信息失败：Permission denied",
    { action: "open_task", retryAllowed: false, hasRun: true, surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.match(probePerm.summary, /没有读取权限/);
  assert.doesNotMatch(probePerm.fullText, /写入权限/);

  // 3. 产物保存 No such file or directory 不可说源文件缺失
  const commitMissing = formatTaskFailureDisplay(
    "产物落盘失败：No such file or directory",
    { action: "open_task", retryAllowed: false, hasRun: true, surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.match(commitMissing.summary, /保存目录或临时文件不存在/);
  assert.doesNotMatch(commitMissing.fullText, /源文件|原文件|落盘/);

  // 4. 源封装校验失败 不可说输出文件校验未通过
  const sourceVal = formatTaskFailureDisplay(
    "源封装校验失败：校验失败",
    { action: "open_task", retryAllowed: false, hasRun: true, surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.equal(sourceVal.summary, "源录像文件检查未通过");
  assert.doesNotMatch(sourceVal.fullText, /输出|详情/);
  assert.match(sourceVal.actionHint ?? "", /查看任务/);

  // 5. 转封装超时不可重试时绝不可要求重试或提自定义命令
  const remuxTimeoutNoRetry = formatTaskFailureDisplay(
    "转封装超时（30 秒）",
    { action: "open_task", retryAllowed: false, hasRun: true, surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.equal(remuxTimeoutNoRetry.summary, "录像没能转换成目标格式（超时）");
  assert.doesNotMatch(remuxTimeoutNoRetry.fullText, /重试|自定义命令/);
  assert.match(remuxTimeoutNoRetry.actionHint ?? "", /查看任务/);

  // 自定义后处理超时才提自定义命令
  const customTimeoutRetry = formatTaskFailureDisplay(
    "自定义后处理超时（60 秒）",
    { action: "retry_post", retryAllowed: true, hasRun: true, surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.match(customTimeoutRetry.actionHint ?? "", /自定义命令超时时间/);
  assert.match(customTimeoutRetry.actionHint ?? "", /重试后处理/);

  // 6. 非烧录无视频流不可假设是在烧录弹幕
  const nonBurnNoVideo = formatTaskFailureDisplay(
    "转封装失败：没有视频流",
    { action: "retry_post", retryAllowed: true, taskKind: "post", surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.equal(nonBurnNoVideo.summary, "文件里没有画面（无视频流）");
  assert.doesNotMatch(nonBurnNoVideo.fullText, /烧录|重试后处理/);

  // 7. 空/空白消息仍严格遵守 retryAllowed 与真实按钮（复现 qa-empty-before.png）
  for (const blank of [null, "", "   "]) {
    for (const [action, taskKind, expectedBtn] of [
      ["retry_post", "post", /重试后处理/],
      ["retry_post", "remux", /重试后处理/],
      ["retry_burn", "burn", /重试烧录/],
      ["retry_finalize", "finalize", /重试收尾/],
    ]) {
      const retryable = formatTaskFailureDisplay(
        blank,
        { action, retryAllowed: true, hasRun: true, incidentCode: "task_failed", taskKind, surface: "pending" },
        tZh,
        "zh-CN",
      );
      assert.match(retryable.actionHint ?? "", expectedBtn);
      assert.doesNotMatch(retryable.actionHint ?? "", /无法直接重试/);
      if (taskKind === "remux") assert.equal(retryable.summary, "录像没能转换成目标格式");
    }
    const nonRetryable = formatTaskFailureDisplay(
      blank,
      { action: "retry_post", retryAllowed: false, hasRun: true, incidentCode: "task_failed", taskKind: "post", surface: "pending" },
      tZh,
      "zh-CN",
    );
    assert.match(nonRetryable.actionHint ?? "", /无法直接重试.*详情/);
  }
  const danmakuKind = formatTaskFailureDisplay("", { taskKind: "danmaku", retryAllowed: false, surface: "drawer" }, tZh, "zh-CN");
  assert.equal(danmakuKind.summary, "没能生成弹幕字幕文件");

  // 8. history 页无重试时按钮是“详情”而非“查看任务”；无详情按钮时不建议点详情
  const historyNoRetry = formatTaskFailureDisplay(
    "转封装失败：受控失败，等待重试",
    { action: "open_task", retryAllowed: false, hasRun: true, taskKind: "post", surface: "history" },
    tZh,
    "zh-CN",
  );
  assert.equal(historyNoRetry.actionHint, "无法直接重试，点击“详情”核对文件和失败记录");
  assert.doesNotMatch(historyNoRetry.fullText, /查看任务/);

  const noDetailsBtn = formatTaskFailureDisplay(
    "转封装失败：输出校验未通过",
    { action: "open_room", retryAllowed: false, hasRun: false, taskKind: "post", surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.doesNotMatch(noDetailsBtn.fullText, /详情|查看任务/);

  // 9. 输出文件不存在 / 泛化不存在 / 管道断开 / 文件占用 / 设备 I/O
  const outputMissing = formatTaskFailureDisplay(
    "转封装失败：Error opening output file: No such file or directory",
    { action: "open_task", retryAllowed: false, hasRun: true, surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.match(outputMissing.summary, /保存目录或临时文件不存在/);
  assert.doesNotMatch(outputMissing.summary, /源文件/);

  const ambiguousMissing = formatTaskFailureDisplay(
    "转封装失败：No such file or directory",
    { action: "open_task", retryAllowed: false, hasRun: true, surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.match(ambiguousMissing.summary, /找不到所需的文件或目录/);
  assert.doesNotMatch(ambiguousMissing.summary, /源文件|保存目录/);

  const pipeErr = formatTaskFailureDisplay(
    "Remux failed: Broken pipe (os error 32)",
    { action: "open_task", retryAllowed: false, hasRun: true, surface: "pending" },
    tEn,
    "en-US",
  );
  assert.match(pipeErr.summary, /data pipe closed early/i);
  assert.doesNotMatch(pipeErr.summary, /not found/i);

  const busyErr = formatTaskFailureDisplay(
    "转封装失败：The process cannot access the file because it is being used by another process. (os error 32)",
    { action: "open_task", retryAllowed: false, hasRun: true, surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.match(busyErr.summary, /其他程序占用/);

  const ioDevErr = formatTaskFailureDisplay(
    "转封装失败：Input/output error (os error 5)",
    { action: "open_task", retryAllowed: false, hasRun: true, surface: "pending" },
    tZh,
    "zh-CN",
  );
  assert.match(ioDevErr.summary, /读写设备或文件时出错/);
  assert.doesNotMatch(ioDevErr.fullText, /权限/);

  const ffprobeFix = formatTaskFailureDisplay("未找到 ffprobe", { taskKind: "post", retryAllowed: false, surface: "drawer" }, tZh, "zh-CN");
  assert.match(ffprobeFix.actionHint ?? "", /同目录带 ffprobe 的 FFmpeg 可执行文件/);

  // 组合短语去重：预检查不自带“后重试/try again/retry”，动态重试指令只出现一次
  for (const [msg, expectedRe] of [
    ["转封装失败：Broken pipe (os error 32)", /磁盘或网络状态/],
    ["转封装失败：The process cannot access the file because it is being used by another process. (os error 32)", /关闭占用该文件的程序/],
    ["转封装失败：Input/output error (os error 5)", /存储设备连接与状态/],
    ["转封装超时（30 秒）", /等待系统或磁盘空闲/],
    ["自定义后处理超时（60 秒）", /调大自定义命令超时时间/],
  ]) {
    const zhOut = formatTaskFailureDisplay(msg, { action: "retry_post", retryAllowed: true, hasRun: true, surface: "pending" }, tZh, "zh-CN");
    assert.match(zhOut.actionHint ?? "", expectedRe);
    assert.equal((zhOut.actionHint ?? "").match(/重试/g)?.length, 1, `zh duplicate retry for ${msg}: ${zhOut.actionHint}`);
    const enOut = formatTaskFailureDisplay(msg, { action: "retry_post", retryAllowed: true, hasRun: true, surface: "pending" }, tEn, "en-US");
    assert.equal((enOut.actionHint ?? "").match(/retry|try again/gi)?.length, 1, `en duplicate retry for ${msg}: ${enOut.actionHint}`);
  }

  // 10. 脱敏边界：原始 diagnostic 也不含凭据/堆栈
  const leaky = formatTaskFailureDisplay(
    "转封装失败：Cookie: SESSDATA=abc123\n    at internal (/x.ts:1:1)",
    { action: "retry_post", retryAllowed: false, surface: "drawer" },
    tZh,
    "zh-CN",
  );
  assert.doesNotMatch(leaky.fullText, /abc123|internal|x\.ts/);
  assert.doesNotMatch(leaky.diagnostic ?? "", /abc123|internal|x\.ts/);
});

test("incidentDetailParts / prepareIncidentDisplays 消除监控重复且保留搜索与脱敏", () => {
  const ffmpeg = incidentDetailParts({ code: "ffmpeg_missing", detail: null, action: "open_storage" }, tZh, (v) => v ?? null, { action: "open_storage" }, "zh-CN");
  assert.ok(ffmpeg && ffmpeg.summary.includes("FFmpeg"));
  assert.match(ffmpeg.actionHint ?? "", /指定 FFmpeg 路径，或先在系统安装/);
  const diskHint = incidentDetailParts({ code: "disk_low", detail: String(512 * 1024 * 1024), action: "open_storage" }, tZh, (v) => v ?? null, { action: "open_storage" }, "zh-CN");
  assert.match(diskHint?.actionHint ?? "", /手动释放磁盘空间/);
  assert.doesNotMatch(diskHint?.actionHint ?? "", /清理旧录像/);
  assert.doesNotMatch(zh.settings.ffmpegAssMissing, /上方/);
  assert.doesNotMatch(zh.settings.ffmpegMissing, /上方/);
  assert.doesNotMatch(en.settings.ffmpegAssMissing, /above/i);
  assert.doesNotMatch(en.settings.ffmpegMissing, /above/i);
  const settingsSrc = fs.readFileSync(new URL("../src/features/settings/SettingsView.tsx", import.meta.url), "utf8");
  assert.match(settingsSrc, /\{ffmpeg && !ffmpeg\.path \? \([\s\S]{0,160}ffmpegMissing[\s\S]{0,160}ffmpeg && !ffmpeg\.ass/);

  const disk = incidentDetailParts({ code: "disk_low", detail: String(512 * 1024 * 1024), action: "open_storage" }, tZh, (v) => v ?? null, { action: "open_storage" }, "zh-CN");
  assert.ok(disk && /512 MB/.test(disk.summary) && /1 GB/.test(disk.summary) && /媒体库目录/.test(disk.summary));

  const loginWithBtn = incidentDetailParts({ code: "login_expired", detail: "bilibili", action: "open_account" }, tZh, (v) => v ?? null, { accountAllowed: true }, "zh-CN");
  assert.equal((loginWithBtn?.fullText.match(/重新扫码/g) ?? []).length, 1);

  const loginNoBtn = incidentDetailParts({ code: "login_expired", detail: "bilibili", action: "open_account" }, tZh, (v) => v ?? null, { accountAllowed: false }, "zh-CN");
  assert.doesNotMatch(loginNoBtn?.actionHint ?? "", /点击“打开账号”/);

  // monitor_backoff retry 不再重复“放慢/自动重试”
  const retryBackoff = incidentDetailParts(
    { code: "monitor_backoff", detail: "retry", action: "open_room", roomId: "r1" },
    tZh,
    (v) => v ?? null,
    { action: "open_room", roomId: "r1" },
    "zh-CN",
  );
  assert.equal(retryBackoff?.summary, "本次检查暂缓，稍后自动重试");
  assert.equal(retryBackoff?.actionHint, "无需手动操作，也可点击“打开直播间”查看状态");

  const pausedBackoff = incidentDetailParts(
    { code: "monitor_backoff", detail: "paused", action: "open_room", roomId: "r1" },
    tZh,
    (v) => v ?? null,
    { action: "open_room", roomId: "r1" },
    "zh-CN",
  );
  assert.equal(pausedBackoff?.actionHint, "无需手动操作，也可点击“打开直播间”查看状态");

  const displays = prepareIncidentDisplays(
    [
      {
        id: "inc-missing",
        code: "task_failed",
        scope: "task",
        at: 1700000000,
        detail: "转封装失败：受控失败，等待重试 missing token=should_redact",
        action: "retry_post",
      },
    ],
    {
      incidentTitle: () => "Anchor",
      incidentDetail: (inc, context) => incidentDetailText(inc, tZh, (v) => v ?? null, context, "zh-CN"),
      translate: tZh,
      accountPlatforms: new Set(),
    },
  );
  const item = displays.get("inc-missing");
  assert.ok(item);
  // 首屏展示的是面向用户的解释，检索仍命中 missing / 受控失败 / 转封装失败
  assert.equal(item.detail, "录像没能转换成目标格式。可前往媒体库或日志查看");
  assert.match(item.searchText, /missing/);
  assert.match(item.searchText, /受控失败/);
  assert.match(item.searchText, /转封装失败/);
  assert.doesNotMatch(item.searchText, /should_redact/);
});

test("确认下播只提示收尾，不把采集结束当成入库成功", () => {
  for (const t of [tZh, tEn]) {
    const ended = formatAppNotice({ kind: "ended", hostName: "Host" }, t);
    assert.match(ended.body, /Host/);
    assert.doesNotMatch(ended.body, /已保存|已入库|saved|in your library/i);
    assert.match(ended.body, /任务|Tasks/);
    assert.match(ended.title, /整理|收尾|finaliz/i);
    assert.equal(ended.toastType, "info");
    assert.equal(formatAppNotice({ kind: "started", hostName: "Host" }, t).toastType, "success");
    assert.equal(formatAppNotice({ kind: "disk_full", hostName: "Host" }, t).toastType, "error");
  }
});

test("设备不兼容和解码失败只建议换画质或重新连接，不虚报重连次数", () => {
  for (const [t, dict] of [[tZh, zh], [tEn, en]]) {
    for (const [code, kind] of [["unsupported_codec", "unsupported"], ["decode_failed", "decode"]]) {
      for (const detail of [null, "当前设备没有兼容的视频编码，请切换画质或重试。"]) {
        const notice = formatAppNotice({ kind: "view_failed", hostName: "Host", code, detail }, t);
        assert.equal(notice.toastType, "error");
        assert.ok(notice.body.includes(dict.watch.playbackError[kind]), notice.body);
        assert.ok(notice.body.includes(dict.watch.playbackError.liveHintQuality), notice.body);
        assert.doesNotMatch(notice.body, /多次|网络|代理|retries|network|proxy|。。|\.\./i);
        if (dict === en) assert.doesNotMatch(notice.body, CJK_RE);
      }
    }
  }
});

test("观看失败通知复用请求错误解释，保留 HTTP 状态且不显示请求地址", () => {
  for (const t of [tZh, tEn]) {
    for (const [code, reason, expected] of [
      ["network", "请求超时：operation timed out", t("error.networkTimeout")],
      [null, "请求超时：总时限已用尽", t("error.networkTimeout")],
      ["network", "HTTP 503", t("error.networkHttp", { status: "503" })],
      ["network", "连接失败：error sending request", t("error.networkRetry")],
      ["parse", "expected value at line 1 column 1", t("error.parseFailed")],
    ]) {
      const detail = (code === "parse" ? "响应解析失败：" : "网络请求失败：") +
        "https://example.org/watch?min_time=123 → " + reason;
      const { body } = formatAppNotice({ kind: "view_failed", hostName: "Host", code, detail }, t);
      assert.ok(body.endsWith(expected), body);
      assert.doesNotMatch(body, /example\.org|https?:|min_time|operation timed out|sending request|at line/);
    }
  }
});

test("观看页和通知保留不同的超时、断流和限流处理建议", () => {
  for (const [t, dict] of [[tZh, zh], [tEn, en]]) {
    for (const [code, detail, key] of [
      ["ffmpeg_failed", "FFmpeg failed: 起播超时（12 秒内没有输出分片）", "liveTimeout"],
      ["media_network", "媒体传输中断", "liveNetwork"],
      ["media_transfer_timeout", "媒体传输超时", "liveTimeout"],
      ["media_timeout", "媒体线路准备超时，请稍后重试", "liveTimeout"],
      ["stream_interrupted", "直播流已中断", "liveNetwork"],
    ]) {
      const display = formatViewFailure(code, detail, t);
      const { body } = formatAppNotice({ kind: "view_failed", hostName: "Host", code, detail }, t);
      assert.equal(display.summary, dict.watch.playbackError[key]);
      assert.equal(display.hint, dict.watch.playbackError.liveHintNetwork);
      assert.ok(body.includes(display.summary) && body.includes(display.hint));
      if (dict === en) assert.doesNotMatch(body, CJK_RE);
    }
    assert.equal(describeError({ code: "media_network", message: "" }, { t }), dict.error.networkRetry);
    assert.equal(describeError({ code: "media_transfer_timeout", message: "" }, { t }), dict.error.networkTimeout);
    assert.equal(formatViewFailure("network", "operation timed out", t).summary, dict.error.networkTimeout);
    assert.equal(formatViewFailure("network", "", t).summary, dict.error.networkRetry);
    assert.equal(formatViewFailure("ffmpeg_missing", "", t).summary, dict.error.ffmpegMissing);
    assert.equal(formatViewFailure(null, "  ", t), null);
    const busy = t === tZh ? "本机媒体中转繁忙" : "The local media relay is busy.";
    assert.deepEqual(formatViewFailure("media_busy", busy, t), { summary: busy, hint: null });
    assert.equal(describeError({ code: "media_busy", message: busy }, { t }), busy);
    const limited = t === tZh ? "平台请求过快，请 30 秒后重试" : "Too many requests. Retry in 30 seconds.";
    assert.deepEqual(formatViewFailure("platform_throttled", limited, t), { summary: limited, hint: null });
  }
});

test("Fake-IP 图片提示只解释隧道设置，不包含图片地址或代理凭据", () => {
  for (const [t, dict] of [[tZh, zh], [tEn, en]]) {
    const hint = formatAppNotice({ kind: "image_tunnel_missing", hostName: "", detail: "private.example" }, t);
    assert.equal(hint.title, dict.notice.imageTunnel.title);
    assert.equal(hint.toastType, "warning");
    assert.match(hint.body, /Fake-IP.*TUN/);
    assert.doesNotMatch(hint.body, /private\.example/);
    assert.equal(hint.actionLabel, dict.notice.proxyUnavailable.openSettings);
  }
});

test("formatAppNotice、ToastStack、WatchPage 与补充调用点脱敏和悬浮保护", () => {
  const emptyFailed = formatAppNotice({ kind: "failed", hostName: "主播A", detail: "" }, tZh);
  assert.equal(emptyFailed.body, "主播A 的录制异常中断，请到任务中心查看原因");

  const secretFailed = formatAppNotice(
    { kind: "failed", hostName: "主播A", detail: "token=abc999\n    at internal (/a.ts:1:1)" },
    tZh,
  );
  assert.doesNotMatch(secretFailed.body, /abc999|internal|a\.ts/);
  assert.match(secretFailed.body, /任务中心查看详情/);

  const emptyViewEn = formatAppNotice({ kind: "view_failed", hostName: "Host", detail: "   " }, tEn);
  assert.equal(emptyViewEn.body, "Could not play the stream from Host. Click Reconnect or try another quality.");

  const toastSrc = fs.readFileSync(new URL("../src/components/arc/toast-stack/toast-stack.tsx", import.meta.url), "utf8");
  const toastCss = fs.readFileSync(new URL("../src/components/arc/toast-stack/toast-stack.module.css", import.meta.url), "utf8");
  assert.match(toastSrc, /className=\{styles\.line\}\s+title=\{toast\.title\}/);
  assert.match(toastCss, /\.line\s*\{[^}]*-webkit-line-clamp:\s*3;/);

  const watchSrc = fs.readFileSync(new URL("../src/features/watch/WatchPage.tsx", import.meta.url), "utf8");
  const faultBlock = watchSrc.slice(watchSrc.indexOf("{danmakuFaultKey && !chatNoticeVisible"), watchSrc.indexOf("{danmakuFaultKey && !chatNoticeVisible") + 500);
  assert.doesNotMatch(faultBlock, /media-caption/);
  assert.match(faultBlock, /pointer-events-auto/);
  assert.match(faultBlock, /title=\{t\(danmakuFaultKey\)\}/);

  const roomRecSrc = fs.readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  assert.match(roomRecSrc, /sanitizeDisplayText\(preflight\.blockedDetail\)/);
  assert.match(roomRecSrc, /playingPostJob\.message[\s\S]{0,400}title=\{safeJobMessage\}/);

  const accountSrc = fs.readFileSync(new URL("../src/features/settings/AccountSection.tsx", import.meta.url), "utf8");
  assert.match(accountSrc, /sanitizeDisplayText\(item\.refreshStatus\.message \?\? ""\)/);

  const overviewSrc = fs.readFileSync(new URL("../src/features/tasks/PlatformOverviewDrawer.tsx", import.meta.url), "utf8");
  assert.match(overviewSrc, /sanitizeDisplayText\(row\.health\.message\)/);

  const errBoundarySrc = fs.readFileSync(new URL("../src/components/ErrorBoundary.tsx", import.meta.url), "utf8");
  assert.doesNotMatch(errBoundarySrc, /\.stack\b/);
  assert.match(errBoundarySrc, /sanitizeErrorSummary/);
});

test("SSR 渲染 PendingIncidentRow 验证截图场景、无自相矛盾、title/aria 与隐私边界", async () => {
  const { PendingIncidentRow } = await server.ssrLoadModule("/src/features/tasks/TaskListRows.tsx");
  const { default: i18n } = await server.ssrLoadModule("/src/i18n/index.ts");
  const longSecret =
    "转封装失败：受控失败，等待重试 missing " +
    "https://u:pw@cdn.example.com/live.flv?room_id=9&sign=secret_sig " +
    "Cookie: SESSDATA=secret_cookie\n    at stackFrame (/tmp/secret.ts:1:1)";

  for (const lang of ["zh-CN", "en-US"]) {
    await i18n.changeLanguage(lang);
    const html = render(
      h(
        I18nextProvider,
        { i18n },
        h(PendingIncidentRow, {
          incident: {
            id: "inc-1",
            code: "task_failed",
            scope: "task",
            at: 1700000000,
            detail: longSecret,
            action: "open_task",
          },
          run: { id: "session:1", state: "failed", stage: "done", startedAt: 1700000000, tasks: [], clips: [], stages: [] },
          incidentTitle: () => "Demo room",
          incidentDetail: (inc, context) =>
            incidentDetailText(inc, (k, p) => (p ? i18n.t(k, p) : i18n.t(k)), (v) => v ?? null, context, lang),
          onRetry: undefined,
        }),
      ),
    );
    assert.match(html, /tasks-detail-stack/);
    assert.match(html, /tasks-detail-line/);
    assert.match(html, /tasks-detail-hint/);
    assert.doesNotMatch(html, /secret_sig|secret_cookie|stackFrame|u:pw@|受控失败|入口|（可重试）/);
    if (lang === "zh-CN") {
      assert.match(html, /录像没能转换成目标格式/);
      assert.match(html, /点击“查看任务”核对文件和失败记录/);
    } else {
      assert.match(html, /Could not convert the recording to the target format/);
      assert.match(html, /Click “View task” to check files and failure records/);
    }

    // 实机复现行：task_history.message 为 NULL 且实际可重试时，不得说“无法直接重试”
    const retryBlankHtml = render(
      h(
        I18nextProvider,
        { i18n },
        h(PendingIncidentRow, {
          incident: {
            id: "inc-blank",
            code: "task_failed",
            scope: "task",
            taskId: "t-post-1",
            at: 1700000000,
            detail: null,
            action: "retry_post",
          },
          run: {
            id: "session:2",
            state: "failed",
            stage: "done",
            bytes: 1024,
            startedAt: 1700000000,
            tasks: [{ id: "t-post-1", sessionId: "2", kind: "post", state: "failed", stage: "done", title: "remux", detail: null, message: null, postRetryEligible: true, startedAt: 1700000000, finishedAt: 1700000001, queuedAt: 1700000000, percent: null, clipIndex: 1, clipCount: 1 }],
            clips: [{ sessionId: "2", clipIndex: 1, active: false, status: "failed" }],
            stages: [],
          },
          incidentTitle: () => "Demo blank",
          incidentDetail: (inc, context) =>
            incidentDetailText(inc, (k, p) => (p ? i18n.t(k, p) : i18n.t(k)), (v) => v ?? null, context, lang),
          busy: () => false,
          onRetryTask: () => {},
        }),
      ),
    );
    assert.match(retryBlankHtml, lang === "zh-CN" ? />重试后处理</ : />Retry post-processing</);
    assert.doesNotMatch(retryBlankHtml, lang === "zh-CN" ? /无法直接重试/ : /cannot retry directly/i);
    assert.match(retryBlankHtml, lang === "zh-CN" ? /再点击“重试后处理”/ : /click “Retry post-processing”/i);
  }
});

test("新增与优化的 i18n 键双语齐全、插值一致、英文无中文且不含过时术语", () => {
  const extractVars = (str) => [...str.matchAll(/\{\{(\w+)\}\}/g)].map((m) => m[1]).sort().join(",");
  const zhFailureKeys = Object.keys(zh.tasks.failure).sort();
  const enFailureKeys = Object.keys(en.tasks.failure).sort();
  assert.deepEqual(enFailureKeys, zhFailureKeys);
  for (const key of zhFailureKeys) {
    assert.equal(extractVars(en.tasks.failure[key]), extractVars(zh.tasks.failure[key]), `vars mismatch tasks.failure.${key}`);
    assert.doesNotMatch(en.tasks.failure[key], CJK_RE, `en tasks.failure.${key} leaks CJK`);
    assert.doesNotMatch(zh.tasks.failure[key], /入口|落盘|登记单|安装或指定/);
  }
  for (const key of Object.keys(zh.error)) {
    assert.equal(extractVars(en.error[key]), extractVars(zh.error[key]), `vars mismatch error.${key}`);
    assert.doesNotMatch(en.error[key], CJK_RE, `en error.${key} leaks CJK`);
  }
  for (const key of [
    "incidentFfmpegMissingDetail",
    "incidentFfmpegMissingHint",
    "incidentDiskLowDetail",
    "incidentDiskLowDetailSpace",
    "incidentDiskLowHint",
    "incidentLoginExpiredDetail",
    "incidentLoginExpiredHint",
    "incidentLoginExpiredHintNoAction",
    "incidentMonitorBackoffHint",
    "incidentMonitorBackoffHintOpenRoom",
    "incidentMonitorBackoffRetryHint",
    "incidentMonitorBackoffRetryHintOpenRoom",
    "incidentMonitorBackoffPausedHint",
    "incidentMonitorBackoffPausedHintOpenRoom",
  ]) {
    assert.equal(extractVars(en.tasks[key]), extractVars(zh.tasks[key]), `vars mismatch tasks.${key}`);
    assert.doesNotMatch(en.tasks[key], CJK_RE, `en tasks.${key} leaks CJK`);
  }
  assert.doesNotMatch(zh.tasks.incidentFfmpegMissingHint, /安装或指定/);
  assert.doesNotMatch(en.notice.failed.body, CJK_RE);
  assert.doesNotMatch(en.notice.failed.bodyNoDetail, CJK_RE);
  assert.doesNotMatch(en.notice.viewFailed.body, CJK_RE);
  assert.doesNotMatch(en.notice.viewFailed.bodyNoDetail, CJK_RE);
  assert.doesNotMatch(en.taskDetail.rawDiagnostic, CJK_RE);
  assert.doesNotMatch(en.watch.status.errorHint, CJK_RE);
  assert.doesNotMatch(en.taskDetail.failureSummaryHeading, CJK_RE);
  for (const key of Object.keys(zh.watch.playbackError)) {
    assert.equal(extractVars(en.watch.playbackError[key]), extractVars(zh.watch.playbackError[key]));
    assert.doesNotMatch(en.watch.playbackError[key], CJK_RE, `en watch.playbackError.${key}`);
  }
});

test("一致性回归：已保存未登记、确认弹窗/事件搜索/时间线、抖音登录与代理及播放错误", () => {
  // 1. 已保存但未登记（含中英文及产物落盘前缀）：绝不可误报为未保存或检查磁盘权限
  const publishedCases = [
    ["产物落盘失败：烧录成品已保存到 D:/demo.mp4，重试或重启可补登记：database error: busy", /烧录成品已保存.*尚未加入媒体库/, /先尝试加入媒体库.*重启应用/, /重试烧录/, "retry_burn", true],
    ["后处理成品已保存到 /tmp/demo.mp4，可重试登记：database error: locked", /后处理成品已保存.*尚未加入媒体库/, /先尝试加入媒体库.*重启应用/, /重试后处理/, "retry_post", true],
    ["成品已保存在 /tmp/a.mp4，登记失败：db。重新合并同一组片段可重试登记。", /合并成品已保存.*尚未加入媒体库/, /重新合并同一组片段/, null, "open_task", false],
    ["成品已保存，重启可补登记", /成品已保存.*尚未加入媒体库/, /重启应用再试/, null, "open_task", false],
    ["Failed to save the output: The burn-in file was saved to D:/demo.mp4. Retry or restart to register it: database error: busy", /烧录成品已保存.*尚未加入媒体库/, /重启应用再试/, null, "open_task", false],
    ["FFmpeg failed: Failed to save the output: The burn-in file was saved to D:/demo.mp4. Retry or restart to register it: database error: busy", /烧录成品已保存.*尚未加入媒体库/, /重启应用再试/, null, "open_task", false],
    ["FFmpeg failed: 后处理成品已保存到 /tmp/b.mp4，可重试登记：database error: locked", /后处理成品已保存.*尚未加入媒体库/, /重启应用再试/, null, "open_task", false],
    ["Burned video was saved to D:/demo.mp4. Retry or restart to register it: database error: busy", /烧录成品已保存.*尚未加入媒体库/, /重启应用再试/, null, "open_task", false],
    ["The output was saved to /tmp/a.mp4, but registration failed: db. Merge the same segments again to retry registration.", /合并成品已保存.*尚未加入媒体库/, /重新合并同一组片段/, null, "open_task", false],
  ];
  for (const [raw, sumRe, hintRe, retryRe, action, retryAllowed] of publishedCases) {
    const disp = formatTaskFailureDisplay(raw, { action, retryAllowed, hasRun: true, surface: "pending" }, tZh, "zh-CN");
    assert.match(disp.summary, sumRe, raw);
    assert.doesNotMatch(disp.summary, /没能保存好|磁盘权限/, raw);
    assert.match(disp.actionHint ?? "", hintRe, raw);
    assert.doesNotMatch(disp.actionHint ?? "", /补登记|作为备选/, raw);
    if (retryRe) assert.match(disp.actionHint ?? "", retryRe, raw);
    if (raw.includes("合并") || raw.includes("Merge")) {
      assert.doesNotMatch(disp.actionHint ?? "", /重启|restart/i, raw);
    }
  }
  // 负例：单独未写入失败绝不可误判为已保存未登记
  for (const unsaved of [
    "FFmpeg failed: Failed to save the output: No space left on device",
    "产物落盘失败：没有写入权限",
  ]) {
    const disp = formatTaskFailureDisplay(unsaved, { action: "open_task", retryAllowed: false, hasRun: true, surface: "pending" }, tZh, "zh-CN");
    assert.doesNotMatch(disp.summary, /尚未加入媒体库|成品已保存/, unsaved);
  }
  // 通知/describeError 顺序：短原因 + 建议在前，文件路径在最后（防止 4 行通知截掉原因与建议）
  const pubEnBurn = describeError({ code: "ffmpeg_failed", message: "FFmpeg failed: Failed to save the output: The burn-in file was saved to D:/demo.mp4. Retry or restart to register it: database error: busy" }, { lng: "en-US" });
  assert.match(pubEnBurn, /^Burn-in file was saved, but is not in the media library yet\. Retry burn or restart the app\. File location: D:\/demo\.mp4$/);
  const pubZhPost = describeError({ code: "ffmpeg_failed", message: "FFmpeg failed: 后处理成品已保存到 /tmp/b.mp4，可重试登记：database error: locked" }, { lng: "zh-CN" });
  assert.match(pubZhPost, /^后处理成品已保存，但尚未加入媒体库。请重试后处理或重启应用。文件位置：\/tmp\/b\.mp4$/);
  const pubEnBurnAlt = describeError({ code: "user", message: "Burned video was saved to D:/demo.mp4. Retry or restart to register it: database error: busy" }, { lng: "en-US" });
  assert.match(pubEnBurnAlt, /^Burn-in file was saved, but is not in the media library yet\..*File location: D:\/demo\.mp4$/);
  const pubZhBurn = describeError({ code: "user", message: "产物落盘失败：烧录成品已保存到 D:/demo.mp4，重试或重启可补登记：database error: busy" }, { lng: "zh-CN" });
  assert.match(pubZhBurn, /^烧录成品已保存，但尚未加入媒体库。请重试烧录或重启应用。文件位置：D:\/demo\.mp4$/);
  const pubEnMerge = describeError({ code: "user", message: "成品已保存在 /tmp/a.mp4，登记失败：db。重新合并同一组片段可重试登记。" }, { lng: "en-US" });
  assert.match(pubEnMerge, /^Merged file was saved, but is not in the media library yet\. Merge the same segments again to retry\. File location: \/tmp\/a\.mp4$/);
  assert.doesNotMatch(pubEnMerge, /restart/i);
  // 无路径仍保留“后处理”语义
  assert.equal(
    describeError({ code: "user", message: "成品已保存，后处理登记失败：database error: busy" }, { lng: "zh-CN" }),
    "后处理成品已保存，但尚未加入媒体库。请重试后处理或重启应用。",
  );
  assert.equal(
    describeError({ code: "user", message: "成品已保存，后处理登记失败：database error: busy" }, { lng: "en-US" }),
    "Post-processed file was saved, but is not in the media library yet. Retry post-processing or restart the app.",
  );
  // 长路径脱敏且与 i18n 文案一致（中文标点后内容不被敏感键值正则吞掉）
  assert.match(
    describeError({ code: "user", message: "后处理成品已保存到 /very/long/path/demo.mp4?token=secret123，可重试登记：locked" }, { t: tZh, lng: "zh-CN" }),
    /^后处理成品已保存，但尚未加入媒体库。请重试后处理或重启应用。文件位置：\/very\/long\/path\/demo\.mp4\?token=\*\*\*$/,
  );

  // 2. 录制因磁盘满/目录不可访问中断，且有内容时不可说“没有录成功”
  const recDisk = formatTaskFailureDisplay("录制失败：磁盘空间不足", { incidentCode: "record_failed", action: "open_room", surface: "pending" }, tZh, "zh-CN");
  assert.match(recDisk.summary, /录制已中断：磁盘空间不足/);
  assert.doesNotMatch(recDisk.summary, /没有录成功/);
  const recPartial = formatTaskFailureDisplay("连续续录次数已用尽，已保存录到的内容。", { incidentCode: "record_failed", action: "open_room", surface: "pending" }, tZh, "zh-CN");
  assert.doesNotMatch(recPartial.summary, /没有录到有效内容|没有录成功/);
  assert.match(recPartial.summary, /录制已中断/);

  // 3. qa-previous.png 确认框与 qa-before-event.png 事件检索共用统一摘要，不透传原串或模式枚举，无多余承诺
  const dialogEmptyCustom = formatTaskFailureDisplay("", { action: "retry_post", retryAllowed: true, taskKind: "post", postMode: "custom", hasRun: true, surface: "dialog" }, tZh, "zh-CN");
  assert.equal(dialogEmptyCustom.summary, "自定义后处理没有完成");
  assert.doesNotMatch(dialogEmptyCustom.fullText, /\bcustom\b|重试后处理/);
  const dialogSample = formatTaskFailureDisplay("转封装失败：受控失败，等待重试", { action: "retry_post", retryAllowed: true, taskKind: "post", hasRun: true, surface: "dialog" }, tZh, "zh-CN");
  assert.equal(dialogSample.summary, "录像没能转换成目标格式");
  assert.doesNotMatch(dialogSample.fullText, /受控失败|等待重试|重试后处理/);
  assert.doesNotMatch(zh.tasks.confirmRetryDesc, /已保留的原始文件|自动入库/);
  assert.doesNotMatch(en.tasks.confirmRetryDesc, /preserved original files|imported when finished/i);

  const eventSample = formatTaskFailureDisplay("转封装失败：受控失败，等待重试", { taskKind: "post", retryAllowed: false, surface: "event" }, tZh, "zh-CN");
  assert.equal(eventSample.summary, "录像没能转换成目标格式");
  assert.equal(eventSample.actionHint, null);
  assert.equal(eventSample.diagnostic, "转封装失败：受控失败，等待重试");

  // 4. stageTimeline 在失败任务 message 为空时仍保留 issueTask 与空串 issue，且不混入其他片
  const [timelineRow] = stageTimeline(
    {
      id: "session:t",
      stage: "failed",
      startedAt: 10,
      captureEndedAt: 20,
      stages: [{ key: "post", state: "failed", detail: "convert", percent: null }],
      tasks: [
        { id: "p1", kind: "post", state: "failed", stage: "done", startedAt: 21, finishedAt: 25, message: null, detail: "convert", clipIndex: 1, clipCount: 2 },
        { id: "p2", kind: "post", state: "done", stage: "done", startedAt: 26, finishedAt: 30, message: "other clip ok", detail: null, clipIndex: 2, clipCount: 2 },
      ],
    },
    [],
    false,
    false,
  );
  assert.equal(timelineRow.issue, "");
  assert.equal(timelineRow.issueTask?.id, "p1");
  assert.equal(timelineRow.issueTask?.clipIndex, 1);

  // 5. 登录已过期统一 + 抖音不支持扫码
  for (const text of [
    zh.tasks.authExpired,
    zh.tasks.incidentLoginExpired,
    zh.taskPlatforms.noticeExpiredTitle,
    zh.settings.notifyAuth,
    zh.notice.credentialExpired.title,
    zh.account.expired,
  ]) {
    assert.equal(text, "登录已过期");
  }
  const douyinLogin = incidentDetailParts(
    { code: "login_expired", detail: "douyin", platform: "douyin", action: "open_account" },
    tZh,
    (v) => v ?? null,
    { accountAllowed: true, platform: "douyin" },
    "zh-CN",
  );
  assert.doesNotMatch(douyinLogin?.fullText ?? "", /扫码/);
  assert.match(douyinLogin?.actionHint ?? "", /更新 Cookie/);
  const douyinNoBtn = incidentDetailParts(
    { code: "login_expired", detail: "douyin", platform: "douyin", action: "open_account" },
    tZh,
    (v) => v ?? null,
    { accountAllowed: false, platform: "douyin" },
    "zh-CN",
  );
  assert.doesNotMatch(douyinNoBtn?.fullText ?? "", /扫码|点击“打开账号”/);
  const biliLogin = incidentDetailParts(
    { code: "login_expired", detail: "bilibili", platform: "bilibili", action: "open_account" },
    tZh,
    (v) => v ?? null,
    { accountAllowed: true, platform: "bilibili" },
    "zh-CN",
  );
  assert.match(biliLogin?.actionHint ?? "", /重新扫码或更新 Cookie/);

  // 6. 代理错误用词统一
  assert.equal(zh.proxy.codes.proxy_config, "代理配置有误");
  assert.match(zh.watch.danmakuStatus.proxyConfig, /代理配置有误/);
  assert.match(zh.notice.proxyUnavailable.body, /代理与直连均不可用/);
  assert.match(zh.account.proxyUnavailable, /代理与直连暂时均不可用/);

  // 7. Player.onFatal 直播 vs 本地回放双语可读分类
  for (const code of ["stalled", "manifestLoadTimeOut", "fragLoadError", "mediaError:3", "mediaError:4", "mediaError:2", "mediaError:1", "unknown_code"]) {
    const liveZh = formatPlaybackError(code, "live", tZh, "zh-CN");
    const replayZh = formatPlaybackError(code, "replay", tZh, "zh-CN");
    const liveEn = formatPlaybackError(code, "live", tEn, "en-US");
    const replayEn = formatPlaybackError(code, "replay", tEn, "en-US");
    assert.doesNotMatch(liveZh.summary, /manifestLoad|fragLoad|mediaError|stalled|unknown_code/);
    assert.doesNotMatch(replayZh.summary, /manifestLoad|fragLoad|mediaError|stalled|unknown_code/);
    assert.doesNotMatch(replayZh.fullText, /代理|重新连接/);
    assert.doesNotMatch(liveEn.summary, CJK_RE);
    assert.doesNotMatch(replayEn.summary, CJK_RE);
  }

  // 8. 补登记确认框简洁自然、不重复下方原因/主播，保留动作与对象可识别
  const enConfirmPub = taskActionCopy(tEn, {
    kind: "retry",
    runId: "session:1",
    host: "HostA",
    title: "Title",
    platform: "bilibili",
    platformLabel: "Bilibili",
    roomKey: "1",
    kindLabel: "Custom post-process",
    actionLabel: "Retry post-processing",
    publishedUnregistered: true,
    lines: [],
  });
  assert.equal(enConfirmPub.title, "Retry post-processing?");
  assert.doesNotMatch(enConfirmPub.title, /Start Retry/i);
  assert.match(enConfirmPub.description, /Start retry.*saved Custom post-process file.*media library first/i);
  assert.match(enConfirmPub.description, /restart the app/i);
  assert.doesNotMatch(enConfirmPub.description, /HostA|not in the media library yet|not guaranteed/i);

  const zhConfirmPub = taskActionCopy(tZh, {
    kind: "retry",
    runId: "session:1",
    host: "星图观测员小满",
    title: "Title",
    platform: "bilibili",
    platformLabel: "B 站",
    roomKey: "1",
    kindLabel: "自定义后处理",
    actionLabel: "重试后处理",
    publishedUnregistered: true,
    lines: [],
  });
  assert.equal(zhConfirmPub.title, "重试后处理？");
  assert.match(zhConfirmPub.description, /开始重试.*已保存的自定义后处理成品加入媒体库/);
  assert.match(zhConfirmPub.description, /重启应用再试/);
  assert.doesNotMatch(zhConfirmPub.description, /星图观测员小满|但尚未加入媒体库|补登记|作为备选|不保证一定找回/);

  // 9. commands.rs:501-505 登录过期 AppError::User 统一（抖音仅更新 Cookie；保留具体缺字段报错）
  assert.match(describeError({ code: "user", message: "抖音登录已失效，请重新粘贴 Cookie" }, { t: tZh, lng: "zh-CN" }), /抖音登录已过期，请前往设置 → 账号更新 Cookie/);
  assert.doesNotMatch(describeError({ code: "user", message: "抖音登录已失效，请重新粘贴 Cookie" }, { t: tZh, lng: "zh-CN" }), /扫码/);
  assert.match(describeError({ code: "user", message: "虎牙登录已失效，请重新扫码登录" }, { t: tZh, lng: "zh-CN" }), /虎牙登录已过期.*重新扫码或更新 Cookie/);
  assert.match(describeError({ code: "user", message: "Douyin login has expired. Paste the cookie again." }, { t: tEn, lng: "en-US" }), /Douyin login expired.*update the cookie/i);
  assert.equal(describeError({ code: "user", message: "虎牙登录态缺少 udb_uid，请重新扫码登录" }, { t: tZh, lng: "zh-CN" }), "虎牙登录态缺少 udb_uid，请重新扫码登录");
  assert.match(zh.monitor.importFollow.descriptionHuya, /登录已过期/);

  // 10. formatTaskActionError 格式化可识别 ffmpeg_failed，保留不明错误与详细用户拒绝原因
  assert.match(
    formatTaskActionError(
      { code: "ffmpeg_failed", message: "弹幕烧录失败：当前 ffmpeg 缺少 ass/libass 滤镜，无法烧录" },
      { taskKind: "burn", retryAllowed: false, surface: "media" },
      tZh,
      "zh-CN",
    ),
    /缺少 ass\/libass 滤镜.*先在系统安装带 libass 的 FFmpeg/,
  );
  assert.equal(
    formatTaskActionError({ code: "user", message: "这段录像没有可重试的源文件" }, { taskKind: "post", surface: "media" }, tZh, "zh-CN"),
    "这段录像没有可重试的源文件",
  );
  assert.equal(
    formatTaskActionError({ code: "ffmpeg_failed", message: "FFmpeg failed: mysterious custom exit 42" }, { taskKind: "post", surface: "media" }, tZh, "zh-CN"),
    "FFmpeg 执行失败：mysterious custom exit 42",
  );
  assert.doesNotMatch(en.media.burnCancelledRetryHint, CJK_RE);
  assert.doesNotMatch(en.media.postCancelledRetryHint, CJK_RE);

  // 11. 三轮可读性回归：直播无切线路提示、超时文案通用且区分直播/回放
  assert.equal(zh.watch.playbackError.liveTimeout, "直播加载超时");
  assert.equal(zh.watch.playbackError.replayTimeout, "录像加载超时");
  assert.equal(en.watch.playbackError.liveTimeout, "Timed out loading the live stream");
  assert.equal(en.watch.playbackError.replayTimeout, "Timed out loading the recording");
  for (const key of ["liveHintReconnect", "liveHintNetwork", "liveHintQuality"]) {
    assert.doesNotMatch(zh.watch.playbackError[key], /线路/, `zh ${key}`);
    assert.doesNotMatch(en.watch.playbackError[key], /\blines?\b/i, `en ${key}`);
  }

  // 12. 抖音过期在通知、账号卡片、平台抽屉均仅引导更新 Cookie，支持扫码平台与未知平台区分明确
  const douyinNoticeZh = formatAppNotice({ kind: "credential_expired", hostName: "主播甲", detail: "douyin" }, tZh);
  assert.match(douyinNoticeZh.body, /更新 Cookie/);
  assert.doesNotMatch(douyinNoticeZh.body, /扫码|重新登录/);
  const douyinNoticeEn = formatAppNotice({ kind: "credential_expired", hostName: "HostA", detail: "douyin" }, tEn);
  assert.match(douyinNoticeEn.body, /update the cookie/i);
  assert.doesNotMatch(douyinNoticeEn.body, /scan|QR|sign in again/i);
  const biliNoticeZh = formatAppNotice({ kind: "credential_expired", hostName: "主播乙", detail: "bilibili" }, tZh);
  assert.match(biliNoticeZh.body, /重新扫码或更新 Cookie/);
  const unknownNoticeZh = formatAppNotice({ kind: "credential_expired", hostName: "主播丙", detail: "other" }, tZh);
  assert.match(unknownNoticeZh.body, /重新登录或更新凭据/);
  assert.doesNotMatch(unknownNoticeZh.body, /扫码/);

  assert.doesNotMatch(zh.account.expiredHintCookie, /扫码|重新登录|凭据/);
  assert.doesNotMatch(en.account.expiredHintCookie, /scan|QR|sign in again|credential/i);
  assert.match(zh.account.expiredHintQr, /重新扫码或更新 Cookie/);
  assert.doesNotMatch(zh.taskPlatforms.noticeExpiredBodyCookie, /扫码|重新登录/);
  assert.doesNotMatch(en.taskPlatforms.noticeExpiredBodyCookie, /scan|QR|sign in again/i);
  assert.match(zh.taskPlatforms.noticeExpiredBodyQr, /重新扫码或更新 Cookie/);
  const accountSrc = fs.readFileSync(new URL("../src/features/settings/AccountSection.tsx", import.meta.url), "utf8");
  assert.match(accountSrc, /spec\.supportsQr \? "account\.expiredHintQr" : "account\.expiredHintCookie"/);
  assert.match(accountSrc, /spec\.supportsQr \? "account\.relogin" : "account\.updateCookie"/);
  const overviewDrawerSrc = fs.readFileSync(new URL("../src/features/tasks/PlatformOverviewDrawer.tsx", import.meta.url), "utf8");
  assert.match(overviewDrawerSrc, /platformSupportsQr\(row\.id\)/);
  assert.match(overviewDrawerSrc, /"noticeExpiredBodyCookie"/);
  assert.match(overviewDrawerSrc, /"noticeExpiredBodyQr"/);

  // 13. 事件检索定位按钮 aria-label 含时间与安全本地化摘要（不含 raw diagnostic/路径）
  const extractVars = (str) => [...str.matchAll(/\{\{(\w+)\}\}/g)].map((m) => m[1]).sort().join(",");
  assert.equal(extractVars(en.taskDetail.eventLocateAria), extractVars(zh.taskDetail.eventLocateAria));
  assert.match(zh.taskDetail.eventLocateAria, /\{\{time\}\}/);
  assert.match(zh.taskDetail.eventLocateAria, /\{\{summary\}\}/);
  assert.doesNotMatch(en.taskDetail.eventLocateAria, CJK_RE);
  assert.doesNotMatch(en.account.expiredHintQr, CJK_RE);
  assert.doesNotMatch(en.account.expiredHintCookie, CJK_RE);
  assert.doesNotMatch(en.account.updateCookie, CJK_RE);
  assert.doesNotMatch(en.taskPlatforms.noticeExpiredBodyQr, CJK_RE);
  assert.doesNotMatch(en.taskPlatforms.noticeExpiredBodyCookie, CJK_RE);
  assert.doesNotMatch(en.notice.credentialExpired.bodyQr, CJK_RE);
  assert.doesNotMatch(en.notice.credentialExpired.bodyCookie, CJK_RE);
  assert.doesNotMatch(en.tasks.confirmRetryPublishedDesc, CJK_RE);
  const eventSearchSrc = fs.readFileSync(new URL("../src/features/tasks/TaskEventSearchDialog.tsx", import.meta.url), "utf8");
  assert.match(eventSearchSrc, /const ariaSummary = failure \? failure\.summary : stageStateText;/);
  const locateAriaMatch = /aria-label=\{t\("taskDetail\.eventLocateAria",\s*\{([\s\S]*?)\}\)\}/.exec(eventSearchSrc);
  assert.ok(locateAriaMatch, "eventLocateAria aria-label not found");
  assert.match(locateAriaMatch[1], /name:\s*label/);
  assert.match(locateAriaMatch[1], /time:\s*formattedTime/);
  assert.match(locateAriaMatch[1], /summary:\s*ariaSummary/);
  assert.doesNotMatch(locateAriaMatch[1], /diagnostic|hit\.message|roomKey/);

  // 14. 剧场失败/取消提示不重复前缀，无重试动作时保留取消状态标签
  const roomRecordingsSrc = fs.readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  assert.match(roomRecordingsSrc, /\{detail \?\?\s*\(playing\.item\.burnState === "cancelled"\s*\? t\("media\.burnCancelled"\)\s*: t\("media\.burnFailed"\)\)\}/);
  assert.match(roomRecordingsSrc, /\{detail \?\?\s*\(playing\.item\.postState === "cancelled"\s*\? t\("media\.postCancelled"\)\s*: t\("media\.postFailed"\)\)\}/);
});

test("导入关注失败/中断/状态查询失败/空列表在五平台均不误报 0 位关注或 100% 完成", async () => {
  const extractVars = (str) => [...str.matchAll(/\{\{(\w+)\}\}/g)].map((m) => m[1]).sort().join(",");
  const { followLoadViewState } = await server.ssrLoadModule("/src/features/monitor/ImportFollowsDialog.tsx");
  const expiredErr = "抖音登录已过期，请前往设置 → 账号更新 Cookie。";

  // 1. 首屏失败无数据（含 qa-expired-follow.png 抖音登录过期）
  for (const source of ["bilibili", "douyu", "douyin", "huya", "soop"]) {
    const emptyErr = followLoadViewState({
      phase: "followError",
      source,
      userCount: 0,
      pageDone: 0,
      pageTotal: 1,
      followErrorMessage: source === "douyin" ? expiredErr : "network error",
      pendingStatusCount: 0,
    });
    assert.equal(emptyErr.kind, "follow_error_empty", source);
    assert.equal(emptyErr.isEmptyFailure, true, source);
    assert.equal(emptyErr.isIncomplete, true, source);
    assert.equal(emptyErr.progressPercent, 0, source);
  }

  // 2. 抖音首屏在播为空、后续分页失败（phase 仍为 ready）：仍属无数据失败，非成功空列表
  const douyinLiveEmptyThenFail = followLoadViewState({
    phase: "ready",
    source: "douyin",
    userCount: 0,
    pageDone: 0,
    pageTotal: 1,
    followErrorMessage: expiredErr,
    pendingStatusCount: 0,
  });
  assert.equal(douyinLiveEmptyThenFail.kind, "follow_error_empty");
  assert.equal(douyinLiveEmptyThenFail.isEmptyFailure, true);
  assert.equal(douyinLiveEmptyThenFail.progressPercent, 0);

  // 3. 抖音首屏已有在播、后续分页失败（含 done===total 边界）：显示未读完，进度严格小于 100%
  const douyinPartial = followLoadViewState({
    phase: "ready",
    source: "douyin",
    userCount: 3,
    pageDone: 0,
    pageTotal: 1,
    followErrorMessage: "timeout",
    pendingStatusCount: 0,
  });
  assert.equal(douyinPartial.kind, "follow_error_partial");
  assert.equal(douyinPartial.isEmptyFailure, false);
  assert.equal(douyinPartial.progressTone, "warn");
  assert.equal(douyinPartial.progressPercent, 4);

  const douyinPartialClamped = followLoadViewState({
    phase: "ready",
    source: "douyin",
    userCount: 3,
    pageDone: 1,
    pageTotal: 1,
    followErrorMessage: "timeout",
    pendingStatusCount: 0,
  });
  assert.equal(douyinPartialClamped.kind, "follow_error_partial");
  assert.equal(douyinPartialClamped.progressPercent, 96);

  // 4. 翻页中断或 SOOP 返回部分数据时，保留列表与进度比例，不误报 100%
  for (const source of ["bilibili", "douyu", "huya", "soop"]) {
    const partial = followLoadViewState({
      phase: source === "soop" ? "partial" : "followError",
      source,
      userCount: 50,
      pageDone: 1,
      pageTotal: 4,
      followErrorMessage: "timeout",
      pendingStatusCount: 0,
    });
    assert.equal(partial.kind, "follow_error_partial", source);
    assert.equal(partial.isEmptyFailure, false, source);
    assert.equal(partial.progressPercent, 25, source);
    assert.equal(partial.progressTone, "warn", source);
  }

  // 5. B 站仅状态查询失败 / 部分状态待查与关注列表失败严格分开
  const biliStatusErr = followLoadViewState({
    phase: "statusError",
    source: "bilibili",
    userCount: 50,
    pageDone: 1,
    pageTotal: 1,
    followErrorMessage: "status failed",
    pendingStatusCount: 50,
  });
  assert.equal(biliStatusErr.kind, "status_error");
  assert.equal(biliStatusErr.isEmptyFailure, false);
  assert.equal(biliStatusErr.progressPercent, 50);
  assert.equal(biliStatusErr.progressTone, "warn");

  const biliStatusPending = followLoadViewState({
    phase: "ready",
    source: "bilibili",
    userCount: 50,
    pageDone: 1,
    pageTotal: 1,
    followErrorMessage: "rate limited",
    pendingStatusCount: 12,
  });
  assert.equal(biliStatusPending.kind, "status_pending");
  assert.equal(biliStatusPending.isEmptyFailure, false);
  assert.equal(biliStatusPending.progressPercent, 50);
  assert.equal(biliStatusPending.progressTone, "warn");

  // 6. 真正成功空列表与有数据列表维持 ready / 100%
  for (const source of ["bilibili", "douyu", "douyin", "huya", "soop"]) {
    const trueEmpty = followLoadViewState({
      phase: "ready",
      source,
      userCount: 0,
      pageDone: 1,
      pageTotal: 1,
      followErrorMessage: "",
      pendingStatusCount: 0,
    });
    assert.equal(trueEmpty.kind, "ready", source);
    assert.equal(trueEmpty.isEmptyFailure, false, source);
    assert.equal(trueEmpty.progressPercent, 100, source);
  }

  // 7. 新增双语文案键一致、插值匹配、英文无中文、不出现误导文案
  const newKeys = [
    "followFailedSummary",
    "followPartialSummary",
    "statusFailedSummary",
    "statusPendingSummary",
    "statusPartial",
    "emptyFollowFailed",
  ];
  for (const key of newKeys) {
    assert.equal(typeof zh.monitor.importFollow[key], "string", `zh missing ${key}`);
    assert.equal(typeof en.monitor.importFollow[key], "string", `en missing ${key}`);
    assert.equal(
      extractVars(en.monitor.importFollow[key]),
      extractVars(zh.monitor.importFollow[key]),
      `vars mismatch monitor.importFollow.${key}`,
    );
    assert.doesNotMatch(en.monitor.importFollow[key], CJK_RE, `en monitor.importFollow.${key}`);
  }
  assert.doesNotMatch(zh.monitor.importFollow.followFailedSummary, /0 位关注|为空/);
  assert.doesNotMatch(zh.monitor.importFollow.emptyFollowFailed, /为空/);
  assert.doesNotMatch(zh.monitor.importFollow.statusPartial, /部分关注读取失败/);

  // 8. 组件接线验证：状态文案、进度条、提示横幅、空态均经 loadState 驱动，B 站状态失败不混用 pagePartial
  const dialogSrc = fs.readFileSync(new URL("../src/features/monitor/ImportFollowsDialog.tsx", import.meta.url), "utf8");
  assert.match(dialogSrc, /style=\{\{\s*width:\s*`\$\{loadState\.progressPercent\}%`\s*\}\}/);
  assert.match(dialogSrc, /loadState\.kind === "follow_error_empty"[\s\S]{0,160}safeFollowError \|\| followFailedFallback/);
  assert.match(dialogSrc, /loadState\.kind === "follow_error_partial"[\s\S]{0,200}monitor\.importFollow\.pagePartial/);
  assert.match(dialogSrc, /source === "bilibili" && phase === "ready" && safeFollowError[\s\S]{0,160}monitor\.importFollow\.statusPartial/);
  assert.match(dialogSrc, /loadState\.isEmptyFailure[\s\S]{0,160}monitor\.importFollow\.emptyFollowFailed[\s\S]{0,60}action:\s*resumeButtonLabel/);
  assert.match(dialogSrc, /monitor\.importFollow\.emptyFollows/);
  assert.match(dialogSrc, /monitor\.importFollow\.emptyFilter/);
});

test("五轮网络/技术 parse 错误统一且不吞业务原因，导入关注未核实计数用短横且游标判定独立于翻译", async () => {
  const { followFilterCountText } = await server.ssrLoadModule("/src/features/monitor/ImportFollowsDialog.tsx");
  const tZh = makeT(zh);
  const tEn = makeT(en);

  // 1. error.networkRetry 与 account.networkRetry 保持双语一致
  assert.equal(zh.error.networkRetry, zh.account.networkRetry);
  assert.equal(en.error.networkRetry, en.account.networkRetry);

  // 2. 复现 qa-net-zh-old.png 与 qa-net-en-old.png（对象与字符串形态）
  const zhTimeoutMsg = "网络请求失败：https://example.invalid/follow → 请求超时：operation timed out";
  const enConnectMsg = "Network request failed: https://example.invalid/follow → 连接失败：error sending request";
  const zhTimeoutOut = describeError({ code: "network", message: zhTimeoutMsg }, { t: tZh, lng: "zh-CN" });
  assert.equal(zhTimeoutOut, "请求超时，请检查网络后重试。");
  assert.doesNotMatch(zhTimeoutOut, /https?:|example\.invalid|operation timed out|断网|授权|代理/);
  assert.equal(describeError(zhTimeoutMsg, { t: tZh, lng: "zh-CN" }), "请求超时，请检查网络后重试。");

  const enConnectOut = describeError({ code: "network", message: enConnectMsg }, { t: tEn, lng: "en-US" });
  assert.equal(enConnectOut, "Network request failed. Check your network and try again.");
  assert.doesNotMatch(enConnectOut, /https?:|example\.invalid|连接失败|error sending request|offline|proxy|auth/i);
  assert.equal(describeError(enConnectMsg, { t: tEn, lng: "en-US" }), "Network request failed. Check your network and try again.");
  assert.equal(
    describeError({ code: "network", message: "Network request failed: https://example.invalid/follow → 请求超时：总时限已用尽" }, { t: tEn, lng: "en-US" }),
    "The request timed out. Check your network and try again.",
  );
  assert.equal(
    describeError({ code: "network", message: "网络请求失败：https://example.invalid/follow → HTTP 502" }, { t: tZh, lng: "zh-CN" }),
    "请求失败（HTTP 502），请稍后重试。",
  );
  assert.equal(
    describeError({ code: "network", message: "网络请求失败：https://example.invalid/follow → HTTP 502" }, { t: tEn, lng: "en-US" }),
    "Request failed (HTTP 502). Try again later.",
  );
  assert.equal(
    describeError({ code: "network", message: "网络请求失败：https://example.invalid/follow → 读取响应体失败：unexpected EOF" }, { t: tZh, lng: "zh-CN" }),
    "网络请求失败，请检查网络后重试。",
  );
  assert.equal(describeError({ code: "network", message: "" }, { t: tZh, lng: "zh-CN" }), "网络请求失败，请检查网络后重试。");

  // 3. 保留有价值的凭据/代理配置/地址/业务/游标/限流信息
  assert.equal(
    describeError({ code: "network", message: "网络请求失败：抖音 Cookie 头无效：bad header" }, { t: tZh, lng: "zh-CN" }),
    "网络请求失败：抖音 Cookie 头无效：bad header",
  );
  assert.equal(
    describeError({ code: "network", message: "网络请求失败：代理端点缺失" }, { t: tZh, lng: "zh-CN" }),
    "网络请求失败：代理端点缺失",
  );
  assert.equal(
    describeError({ code: "network", message: "网络请求失败：https://example.invalid/follow → 请求地址不能包含凭据" }, { t: tZh, lng: "zh-CN" }),
    "请求地址不能包含凭据",
  );
  assert.equal(
    describeError({ code: "network", message: "cursor invalid" }, { t: tEn, lng: "en-US" }),
    "cursor invalid",
  );
  assert.equal(
    describeError({ code: "platform_throttled", message: "平台请求过快，请 30 秒后重试" }, { t: tZh, lng: "zh-CN" }),
    "平台请求过快，请 30 秒后重试",
  );

  // 4. 技术性 parse 错误脱去 URL 与 serde 细节，保留业务缺失字段与游标错误
  assert.equal(
    describeError({ code: "parse", message: "响应解析失败：https://example.invalid/follow → expected value at line 1 column 1" }, { t: tZh, lng: "zh-CN" }),
    "平台返回的数据格式异常，请稍后重试。",
  );
  assert.equal(
    describeError({ code: "parse", message: "Failed to parse the response: https://example.invalid/follow → EOF while parsing a value at line 1 column 0" }, { t: tEn, lng: "en-US" }),
    "The platform returned unexpected data. Try again later.",
  );
  assert.equal(
    describeError({ code: "parse", message: "响应解析失败：https://example.invalid/follow → 响应体超过上限（2097152 字节）" }, { t: tZh, lng: "zh-CN" }),
    "平台返回的数据过大，请稍后重试。",
  );
  assert.equal(
    describeError({ code: "parse", message: "响应解析失败：抖音个人信息缺少 uid，无法读取关注列表" }, { t: tZh, lng: "zh-CN" }),
    "响应解析失败：抖音个人信息缺少 uid，无法读取关注列表",
  );
  assert.equal(
    describeError({ code: "parse", message: "响应解析失败：https://example.invalid/follow → 游标参数无效" }, { t: tZh, lng: "zh-CN" }),
    "游标参数无效",
  );
  // 真实抖音 URL 必带 min_time/max_time：不得因 URL 参数名误跳过翻译或泄露 URL
  const realDouyinUrl = "https://www.douyin.com/aweme/v1/web/user/following/list/?min_time=***&max_time=***&count=***";
  const realDouyinTimeoutZh = describeError(
    { code: "network", message: `网络请求失败：${realDouyinUrl} → 请求超时：operation timed out` },
    { t: tZh, lng: "zh-CN" },
  );
  assert.equal(realDouyinTimeoutZh, "请求超时，请检查网络后重试。");
  assert.doesNotMatch(realDouyinTimeoutZh, /https?:|douyin\.com|min_time|max_time|operation timed out/);
  const realDouyinTimeoutEn = describeError(
    { code: "network", message: `Network request failed: ${realDouyinUrl} → 请求超时：operation timed out` },
    { t: tEn, lng: "en-US" },
  );
  assert.equal(realDouyinTimeoutEn, "The request timed out. Check your network and try again.");
  assert.doesNotMatch(realDouyinTimeoutEn, /https?:|douyin\.com|min_time|max_time|operation timed out|请求超时/);
  const realDouyinParseZh = describeError(
    { code: "parse", message: `响应解析失败：${realDouyinUrl} → expected value at line 1 column 1` },
    { t: tZh, lng: "zh-CN" },
  );
  assert.equal(realDouyinParseZh, "平台返回的数据格式异常，请稍后重试。");
  assert.doesNotMatch(realDouyinParseZh, /https?:|douyin\.com|min_time|max_time|expected value/);
  const realDouyinParseEn = describeError(
    { code: "parse", message: `Failed to parse the response: ${realDouyinUrl} → expected value at line 1 column 1` },
    { t: tEn, lng: "en-US" },
  );
  assert.equal(realDouyinParseEn, "The platform returned unexpected data. Try again later.");
  assert.doesNotMatch(realDouyinParseEn, /https?:|douyin\.com|min_time|max_time|expected value/);
  // 带真实 URL 的限流与游标拒绝：剥离 URL 后仍保留可读原因
  assert.equal(
    describeError(
      { code: "network", message: `网络请求失败：${realDouyinUrl} → 平台请求过快，请 30 秒后重试` },
      { t: tZh, lng: "zh-CN" },
    ),
    "平台请求过快，请 30 秒后重试",
  );
  assert.equal(
    describeError(
      { code: "parse", message: `响应解析失败：${realDouyinUrl} → 游标已过期` },
      { t: tZh, lng: "zh-CN" },
    ),
    "游标已过期",
  );
  // 无 arrow 裸 URL 也绝不漏出 URL
  assert.equal(
    describeError({ code: "network", message: `网络请求失败：${realDouyinUrl}` }, { t: tZh, lng: "zh-CN" }),
    "网络请求失败，请检查网络后重试。",
  );

  // 5. 筛选计数：失败无数据时全部短横；B 站状态未知/待查时除“全部”外用短横；局部中断与真正空列表保留数字
  for (const key of ["all", "live", "room", "new", "existing"]) {
    assert.equal(followFilterCountText(key, 0, { kind: "follow_error_empty" }), "—", key);
    assert.equal(followFilterCountText(key, key === "all" ? 2 : 0, { kind: "follow_error_partial" }), key === "all" ? "2" : "0", key);
    assert.equal(followFilterCountText(key, 0, { kind: "ready" }), "0", key);
  }
  assert.equal(followFilterCountText("all", 1, { kind: "status_error" }), "1");
  assert.equal(followFilterCountText("live", 0, { kind: "status_error" }), "—");
  assert.equal(followFilterCountText("room", 0, { kind: "status_error" }), "—");
  assert.equal(followFilterCountText("new", 0, { kind: "status_error" }), "—");
  assert.equal(followFilterCountText("existing", 0, { kind: "status_error" }), "—");
  assert.equal(followFilterCountText("all", 50, { kind: "status_pending" }), "50");
  assert.equal(followFilterCountText("live", 0, { kind: "status_pending" }), "—");

  // 6. resumeDouyin 游标判定只读剥离 URL 后的原始错误正文，不被 URL、超时、登录过期、限流或 JSON 语法错误误判
  const { isCursorRejected } = await server.ssrLoadModule("/src/features/monitor/ImportFollowsDialog.tsx");
  for (const positive of [
    "平台返回错误 10002：cursor expired",
    "Platform returned error 10002: invalid cursor",
    `响应解析失败：${realDouyinUrl} → 游标已过期`,
    "min_time 参数无效",
    "max_time invalid",
    "参数错误",
    "参数无效",
    "参数失效",
    "invalid parameter",
  ]) {
    assert.equal(isCursorRejected(positive), true, `expected cursor rejected: ${positive}`);
  }
  for (const negative of [
    `网络请求失败：${realDouyinUrl} → 请求超时：operation timed out`,
    `Network request failed: ${realDouyinUrl} → 连接失败：error sending request`,
    `网络请求失败：${realDouyinUrl} → HTTP 502`,
    `响应解析失败：${realDouyinUrl} → expected value at line 1 column 1`,
    `响应解析失败：${realDouyinUrl} → invalid type: string "x", expected u64 at line 1 column 5`,
    "https://example.invalid/follow?cursor=123 → connection reset",
    "https://example.invalid/follow?min_time=0&max_time=0",
    "抖音登录已过期，请前往设置 → 账号更新 Cookie。",
    "Douyin login has expired. Paste the cookie again.",
    "抖音登录态已失效，请重新登录（cursor=123）",
    "平台请求过快，请 30 秒后重试",
    "抖音关注列表请求被限流（HTTP 429）",
    "invalid url",
    "",
  ]) {
    assert.equal(isCursorRejected(negative), false, `expected NOT cursor rejected: ${negative}`);
  }
  const dialogSrc = fs.readFileSync(new URL("../src/features/monitor/ImportFollowsDialog.tsx", import.meta.url), "utf8");
  assert.match(dialogSrc, /d\.errorText =\s*err instanceof Error[\s\S]*?setFollowErrorMessage\(describeError\(err\)\);/);
  assert.doesNotMatch(dialogSrc, /d\.errorText = describeError\(err\);/);
  assert.match(dialogSrc, /followFilterCountText\(key, counts\[key\], loadState\)/);
});

test("时间线直接重试最新失败的片段，单项不重复，禁止重试时不提供操作", async () => {
  const { default: Drawer } = await server.ssrLoadModule("/src/features/tasks/TaskDetailDrawer.tsx");
  const { default: i18n } = await server.ssrLoadModule("/src/i18n/index.ts");
  await i18n.changeLanguage("zh-CN");
  const burn = (clipIndex, finishedAt) => ({
    kind: "burn", id: "burn-" + clipIndex, sessionId: "s" + clipIndex, state: "failed",
    clipIndex, clipCount: 3, startedAt: 10, finishedAt, stage: "failed",
    message: clipIndex === 2 ? "磁盘空间不足" : "没有写入权限",
  });
  function buttons(tasks, stale = false, state = "failed", events = []) {
    const run = {
      id: "session:test", roomId: "r", platform: "huya", hostName: "Host", startedAt: 1,
      endedAt: 100, captureEndedAt: 9, state, stage: "burn", clips: [], clipCount: 3,
      stages: [{ key: "burn", state: "failed", detail: null, percent: null }], tasks,
    };
    const html = render(h(I18nextProvider, { i18n }, h(Drawer, {
      run, events, recording: null, initialTab: "timeline", stale, busy: false,
    })));
    return [...html.matchAll(/<button\b[^>]*>.*?<\/button>/gs)]
      .map(([btn]) => btn).filter((btn) => btn.includes(zh.tasks.retryBurn));
  }
  const pair = [burn(2, 20), burn(3, 30)];
  assert.equal(buttons(pair).length, 1);
  assert.match(buttons(pair)[0], /3\s*\/\s*3/);
  assert.match(buttons(pair, true)[0], / disabled/);
  assert.match(buttons([burn(2, 40), burn(3, 30)])[0], /2\s*\/\s*3/);
  assert.equal(buttons([pair[0]]).length, 1);
  assert.equal(buttons(pair, false, "recording").length, 0);
  assert.equal(buttons([pair[0], { ...pair[1], sessionId: null }]).length, 0);
  const tied = [burn(2, 30), burn(3, 30)];
  const events = tied.map((task, index) => ({
    id: 20 + index, taskId: task.id, kind: "burn", at: 30, state: "failed", stage: "failed",
  }));
  assert.equal(buttons(tied).length, 0);
  assert.equal(buttons(tied, false, "failed", events.slice(1)).length, 0);
  assert.match(buttons(tied, false, "failed", events)[0], /3\s*\/\s*3/);
  assert.match(buttons(tied, false, "failed", [{ ...events[0], id: 22 }, events[1]])[0], /2\s*\/\s*3/);
});

test("监控首屏加载时显示未知计数，短期预览只读且不会覆盖定向跳转", async t => {
  const { default: MonitorPage } = await server.ssrLoadModule("/src/features/monitor/MonitorPage.tsx");
  const { ToastStackProvider } = await server.ssrLoadModule("/src/components/arc/toast-stack/toast-stack.tsx");
  const { default: i18n } = await server.ssrLoadModule("/src/i18n/index.ts");
  // VirtualRows 在浏览器布局完成后才测量行高，服务端只检查首帧的文字与交互边界。
  const original = Object.getOwnPropertyDescriptor(globalThis, "ResizeObserver");
  Object.defineProperty(globalThis, "ResizeObserver", { configurable: true, value: class {} });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, "ResizeObserver", original);
    else delete globalThis.ResizeObserver;
  });
  for (const [locale, dict] of [["zh-CN", zh], ["en-US", en]]) {
    await i18n.changeLanguage(locale);
    const page = props => render(h(I18nextProvider, { i18n }, h(ToastStackProvider, null, h(MonitorPage, props))));
    const compact = html => html.replace(/<[^>]+>/g, "").replaceAll(" ", "");
    const initial = page({});
    assert.match(initial, /aria-busy="true"/);
    assert.ok(initial.includes(dict.common.loading));
    assert.ok(compact(initial).includes(dict.monitor.filterAll + "—"));
    assert.ok(compact(initial).includes(dict.monitor.onlyRecording.replaceAll(" ", "") + "—"));
    const previewCache = { read: () => ({ locale, total: 10000, recording: 7, rows: [], expires: Date.now() + 1000 }) };
    const warm = page({ previewCache });
    assert.match(warm, /\sinert=""/);
    assert.ok(compact(warm).includes(dict.monitor.filterAll + "10000"));
    assert.ok(compact(warm).includes(dict.monitor.onlyRecording.replaceAll(" ", "") + "7"));
    assert.equal(page({ previewCache, seed: { roomId: "new", nonce: 1 } }), initial);
  }
});

test("最近检查与调度同步，手动刷新及切换房间时不显示旧时间", async t => {
  const { MonitorDiagnosticRows } = await server.ssrLoadModule("/src/features/monitor/MonitorPage.tsx");
  const { default: i18n } = await server.ssrLoadModule("/src/i18n/index.ts");
  const now = 1_800_000_000;
  t.mock.timers.enable({ apis: ["Date"], now: now * 1000 });
  for (const locale of ["zh-CN", "en-US"]) {
    await i18n.changeLanguage(locale);
    const rel = new Intl.RelativeTimeFormat(locale, { numeric: "auto" });
    const schedule = { roomId: "a", lastCheckedAt: now - 5, lastOutcome: "ok", nextCheckInSecs: 25 };
    const rows = (lastCheckedAt, status) => render(h(I18nextProvider, { i18n }, h(MonitorDiagnosticRows, {
      roomId: "a", roomLabel: "a", lastCheckedAt, status, error: null, onCopy() {},
    })));
    const queued = { ...schedule, queuePosition: 994, nextCheckInSecs: 166 };
    const position = i18n.t("monitor.queueEstimate", { position: 994, n: 166 });
    assert.ok(rows(null, queued).includes(position));
    assert.ok(!rows(null, { ...queued, inflight: true }).includes(position));
    assert.ok(rows(null, { ...queued, inflight: true }).includes(i18n.t("monitor.checking")));
    assert.ok(rows(now - 600, schedule).includes(rel.format(-5, "second")));
    assert.ok(rows(now - 2, schedule).includes(rel.format(-2, "second")));
    assert.equal(rows(now - 600, { ...schedule, roomId: "b" }), rows(now - 600, null));
    assert.ok(rows(null, null).includes("—"));
  }
});

test("监控最近错误和悬浮提示与观看页一致，保留附加说明", async () => {
  const { MonitorDiagnostics } = await server.ssrLoadModule("/src/features/monitor/MonitorPage.tsx");
  const { default: i18n } = await server.ssrLoadModule("/src/i18n/index.ts");
  for (const [lang, t] of [["zh-CN", tZh], ["en-US", tEn]]) {
    await i18n.changeLanguage(lang);
    const error = "网络请求失败：https://example.org/watch?page=1 → 请求超时：operation timed out";
    const summary = formatViewFailure("network", error, t).summary;
    const html = render(h(I18nextProvider, { i18n }, h(MonitorDiagnostics, {
      roomId: "r", roomLabel: "test", error: error + "\nTitle check\n    at stackFrame (/tmp/example.ts:1:1)",
    })));
    assert.ok(html.includes('title="' + summary + '\nTitle check"'));
    assert.ok(html.split(summary).length >= 3);
    assert.doesNotMatch(html, /example\.org|timed out: operation|operation timed out|stackFrame/);
  }
});

test("起播前进程异常退出与正常结束在观看页及通知中分别本地化", () => {
  for (const [t, dict] of [[tZh, zh], [tEn, en]]) {
    for (const [code, detail, key] of [
      ["ffmpeg_failed", "FFmpeg failed: 拉流进程异常退出（退出码 183）", "liveEarlyExit"],
      ["ffmpeg_failed", "拉流进程异常退出（被信号终止）", "liveEarlyExit"],
      ["media_start_failed", "拉流进程异常退出（退出码 -12）", "liveEarlyExit"],
      ["ffmpeg_failed", "直播流在开始播放前已结束", "liveEndedBeforeStart"],
      ["ffmpeg_failed", "FFmpeg failed: The live stream ended before playback started.", "liveEndedBeforeStart"],
    ]) {
      const { summary, hint } = formatViewFailure(code, detail, t);
      const { body } = formatAppNotice({ kind: "view_failed", hostName: "Host", code, detail }, t);
      assert.equal(summary, dict.watch.playbackError[key]);
      assert.equal(hint, dict.watch.playbackError.liveHintReconnect);
      assert.ok(body.includes(summary) && body.includes(hint));
      assert.doesNotMatch(body, /FFmpeg|183|退出码|信号终止/);
      if (dict === en) assert.doesNotMatch(body, CJK_RE);
    }
    assert.equal(formatViewFailure("ffmpeg_failed", "FFmpeg failed: other", t).hint, null);
    assert.equal(formatViewFailure("media_start_failed", "Media route refused", t).summary, "Media route refused");
  }
});

test("录制中断通知与诊断区分，切换语言时不混用原消息或拼接重复句号", () => {
  for (const [t, dict] of [[tZh, zh], [tEn, en]]) {
    for (const [key, variants] of [
      ["causeCaptureExit", ["ffmpeg 异常退出：exit status: 183", "FFmpeg exited unexpectedly: exit code: -1094995529", "ffmpeg 异常退出：signal: 9 (SIGKILL)"]],
      ["causeCaptureStalled", ["直播流长时间没有数据", "The live stream stopped sending data."]],
      ["causeNetworkDenied", ["直播平台暂时拒绝访问，录制已中断。", "The streaming platform temporarily denied access. Recording was interrupted."]],
      ["causeEmptyRecording", ["录制没有产生任何数据", "The recording did not produce any data."]],
    ]) {
      const bodies = variants.map((detail) => formatAppNotice({ kind: "failed", hostName: "Room A", detail }, t).body);
      assert.equal(new Set(bodies).size, 1);
      assert.ok(bodies[0].includes(dict.tasks.failure[key]));
      assert.doesNotMatch(bodies[0], /FFmpeg|exit code|183|SIGKILL|\.\.|。。|。\./i);
      if (dict === en) assert.doesNotMatch(bodies[0], CJK_RE);
      for (const detail of variants) {
        const failure = formatTaskFailureDisplay(detail, { taskKind: "record" }, t, dict === en ? "en-US" : "zh-CN");
        assert.ok(failure.summary.includes(dict.tasks.failure[key]));
        assert.equal(failure.diagnostic, detail);
      }
    }
    const { body } = formatAppNotice({ kind: "failed", hostName: "Room A", detail: "Disk I/O error." }, t);
    assert.match(body, /Disk I\/O error/);
    assert.doesNotMatch(body, /\.\.|。\.|\n/);
    for (const message of ["应用上次退出时任务未完成", "The task was unfinished when the app last exited."]) {
      const display = formatTaskFailureDisplay(message, { taskKind: "remux", action: "retry_post", retryAllowed: true }, t);
      assert.match(display.summary, dict === zh ? /上次退出/ : /last exited/);
      assert.ok(display.actionHint.includes(dict.tasks.retry));
    }
  }
});

test("字幕导出权限错误在媒体页、任务详情和时间线提供同一条可执行建议", () => {
  const errors = [
    '文件读写失败：拒绝访问。 (os error 5) at path "D:/.omnirec-ass-test"',
    'File I/O error: Access is denied. (os error 5) at path "D:/.omnirec-ass-test"',
    'File I/O error: Permission denied (os error 13) at path "/tmp/.omnirec-ass-test"',
    "文件读写失败：没有写入权限",
    "File I/O error: Write permission denied",
  ];
  for (const [lang, t, dict] of [["zh-CN", tZh, zh], ["en-US", tEn, en]]) {
    for (const message of errors) {
      const context = { taskKind: "danmaku", retryAllowed: false };
      const toast = formatTaskActionError({ code: "io", message }, { ...context, surface: "media" }, t, lang);
      for (const surface of ["drawer", "history", "media"]) {
        const display = formatTaskFailureDisplay(message, { ...context, surface }, t, lang);
        assert.equal(display.fullText, toast);
        assert.ok(display.summary.includes(dict.tasks.failure.causeWritePermission));
        assert.match(display.actionHint, /目标文件夹.*重新导出|destination folder.*export again/i);
        assert.doesNotMatch(toast, /omnirec-ass|os error|FFmpeg/i);
      }
    }
    const read = formatTaskActionError({ code: "io", message: "文件读写失败：拒绝访问。 (os error 5)" }, { taskKind: "danmaku", surface: "media" }, t, lang);
    assert.doesNotMatch(read, /os error|没有写入权限|write permission denied/i);
    assert.equal(describeError({ code: "io", message: "文件读写失败：拒绝访问。 (os error 5)" }, { lng: lang }), dict.error.permissionDenied);
    assert.notEqual(describeError({ code: "io", message: "Input/output error (os error 5)" }, { lng: lang }), dict.error.permissionDenied);
    assert.notEqual(describeError({ code: "io", message: "直播平台暂时拒绝访问，录制已中断。" }, { lng: lang }), dict.error.permissionDenied);
  }
});

test("直播与回放视频提供本地化的无障碍名称，播放控件仍可访问", async () => {
  const { default: Player } = await server.ssrLoadModule("/src/features/watch/Player.tsx");
  const { default: i18n } = await server.ssrLoadModule("/src/i18n/index.ts");
  for (const [lang, live, replay] of [["zh-CN", "直播画面", "录像回放画面"], ["en-US", "Live video", "Recorded video"]]) {
    await i18n.changeLanguage(lang);
    for (const [durationMs, label] of [[undefined, live], [6000, replay]]) {
      const html = render(h(I18nextProvider, { i18n }, h(Player, {
        url: "test.m3u8", volume: 0, durationMs, onVolumeChange() {},
      })));
      const shell = html.match(/<div[^>]*data-player-shell[^>]*>/)?.[0] ?? "";
      assert.ok(shell.includes('aria-label="' + label + '"'), shell);
      assert.match(shell, /role="group"/);
      assert.doesNotMatch(shell, /aria-hidden/);
      assert.match(html, /<video\b[^>]*aria-hidden="true"/);
      assert.match(html, /<button[^>]+aria-label="(播放|Play)"/);
    }
  }
});

test("剧院关闭回放与关闭主窗口具有不同的提示、无障碍名称和控件", () => {
  const read = name => fs.readFileSync(new URL("../src/" + name, import.meta.url), "utf8");
  const room = read("features/media/RoomRecordingsPage.tsx");
  const controls = read("components/WindowControls.tsx");
  for (const [locale, replay, win] of [[zh, "关闭回放", "关闭主窗口"], [en, "Close playback", "Close main window"]]) {
    assert.equal(locale.media.close, replay);
    assert.equal(locale.app.windowClose, win);
  }
  for (const attr of ["aria-label", "title"]) {
    assert.ok(room.includes(attr + '={t("media.close")}'));
    assert.ok(controls.includes(attr + '={t("app.windowClose")}'));
  }
  assert.match(room, /onClick=\{\(\) => void closePlay\(\)\}\s+title=\{t\("media.close"\)\}[^]*?<MonitorX/);
  assert.match(controls, /win\.close\(\)/);
});

test("源文件已被移走时，删除提示不能声称已移入回收站", () => {
  const page = fs.readFileSync(new URL("../src/features/media/RoomRecordingsPage.tsx", import.meta.url), "utf8");
  assert.match(page, /if \(outcome === "moved"\) notify\.success\(t\("media\.sourceDeleteDone"\)\);\s*else notify\.warning\(t\("media\.sourceAlreadyMissing"\)\)/);
  assert.match(zh.media.sourceAlreadyMissing, /原位置已不存在.*未移入回收站/);
  assert.match(en.media.sourceAlreadyMissing, /already missing.*Nothing was moved/);
  assert.match(zh.media.sourceDeleteDone, /已移入回收站/);
  assert.match(en.media.sourceDeleteDone, /moved to Trash/);
});

test("stream_not_ready 按精确错误码在双语下本地化且不覆盖其他错误", () => {
  const raw = "直播地址尚未生成：斗鱼显示在播但暂无推流";
  for (const [t, dict, lang] of [[tZh, zh, "zh-CN"], [tEn, en, "en-US"]]) {
    assert.ok(dict.error.streamNotReady);
    assert.deepEqual(formatViewFailure("stream_not_ready", raw, t), {
      summary: dict.error.streamNotReady,
      hint: null,
    });
    assert.equal(describeError({ code: "stream_not_ready", message: "" }, { t, lng: lang }), dict.error.streamNotReady);
    assert.equal(describeError({ code: "stream_not_ready", message: raw }, { lng: lang }), dict.error.streamNotReady);
    assert.equal(describeError({ code: "platform_upstream", message: raw }, { t, lng: lang }), raw);
    assert.equal(describeError(raw, { t, lng: lang }), raw);
  }
  const enText = formatViewFailure("stream_not_ready", raw, tEn).summary;
  assert.doesNotMatch(enText, CJK_RE);
  assert.doesNotMatch(enText, /288016|斗鱼|Douyu|http/i);
});

test("暂挂账号进入需处理列表，恢复后退出，保留原有过期和 SOOP 规则", async () => {
  const { needsAttention } = await server.ssrLoadModule("/src/features/settings/AccountSection.tsx");
  for (const platform of ["douyu", "huya"]) {
    const account = { platform, status: "ok", refreshStatus: { outcome: "suspended" } };
    assert.equal(needsAttention(account), true);
    assert.equal(needsAttention({ ...account, refreshStatus: { outcome: "refreshed" } }), false);
    assert.equal(needsAttention({ ...account, status: "expired" }), true);
  }
  assert.equal(needsAttention({ platform: "soop", status: "ok", refreshStatus: { outcome: "failed" } }), true);
  assert.equal(needsAttention(undefined), false);
});

test("follow recovery keeps selections for the same account and distinguishes unknown verification from expiry", async () => {
  const { sameFollowIdentity } = await server.ssrLoadModule("/src/features/monitor/ImportFollowsDialog.tsx");
  for (const platform of ["bilibili", "douyu", "douyin", "huya"]) {
    assert.equal(sameFollowIdentity(platform + ":42:suspended", platform + ":42:ok"), true);
    assert.equal(sameFollowIdentity(platform + ":42:suspended", platform + ":7:ok"), false);
    assert.equal(sameFollowIdentity(platform + ":42:expired", platform + ":42:ok"), true);
    assert.equal(sameFollowIdentity(platform + ":42:ok", platform + ":7:ok"), false);
    assert.equal(sameFollowIdentity(platform + ":none", platform + ":42:ok"), false);
  }
  for (const code of ["account_changed", "account_login_required", "account_cookie_required", "account_check_unavailable"]) {
    const message = describeError({ code, message: "fallback" });
    assert.doesNotMatch(message, /已过期|已失效|expired|fallback/i);
    assert.match(message, /账号|确认|account|verify/i);
  }
});
