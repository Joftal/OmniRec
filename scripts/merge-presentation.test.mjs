import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import { mergedSelection, mergeRunKind } from "../src/features/tasks/mergePresentation.ts";
import { mergeNotice } from "../src/features/media/mergeNotice.ts";
import { resolveRetainNotice } from "../src/features/media/overlapNotice.ts";

test("only registered outputs receive the output label, even after task history expires", () => {
  const run = { id: "session:output", stages: [{ key: "merging", state: "done" }], tasks: [] };
  assert.equal(mergeRunKind(run), "output");
  assert.equal(mergeRunKind({ ...run, tasks: [{ kind: "merge", state: "done" }] }), "output");
  for (const state of ["done", "running", "queued", "failed", "cancelled", "interrupted"]) {
    const task = { id: "task:old", stages: [{ key: "merging", state }], tasks: [{ kind: "merge", state }] };
    assert.equal(mergeRunKind(task), "task");
  }
  assert.equal(mergeRunKind({ ...run, stages: [{ key: "record", state: "done" }] }), null);
});

test("both locales distinguish a merge task from its saved output", () => {
  for (const [lang, output, task] of [
    ["zh-CN", "合并成片", "合并任务"],
    ["en-US", "Merged output", "Merge task"],
  ]) {
    const { tasks } = JSON.parse(readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url)));
    assert.deepEqual([tasks.mergeOutput, tasks.mergeTask], [output, task]);
  }
});

test("raw chat and overlap notes are informational, independent of a real subtitle failure", () => {
  const base = "已合并";
  const message = "6 条弹幕的回放时间待确认，已保留在原始记录中，可导出。";
  const overlapMessage = "已跳过重复内容约 1 秒";
  const text = [base, overlapMessage, message].join(" ");
  for (const warning of [null, "字幕写入失败"]) {
    assert.deepEqual(mergeNotice(base, { message, overlapMessage, warning }), { text, warning });
  }
  assert.deepEqual(mergeNotice(base, { message: null, overlapMessage: null, warning: null }), {
    text: base, warning: null,
  });
});

test("retained overlap notice uses structured confirmation and protection flags", () => {
  const base = {
    manualNext: true,
    variant: "main",
    skippedMs: 0,
    confirmedOverlap: true,
    chatProtected: false,
    prevClip: 1,
    nextClip: 2,
  };
  assert.deepEqual(resolveRetainNotice(base), { kind: "unsafe", prev: 1, next: 2 });
  assert.deepEqual(resolveRetainNotice({ ...base, chatProtected: true }), {
    kind: "protected",
    prev: 1,
    next: 2,
  });
  // 未确认重合、已安全跳过、非手动下一段或非主版本都不报保留原因。
  assert.equal(resolveRetainNotice({ ...base, confirmedOverlap: false }), null);
  assert.equal(resolveRetainNotice({ ...base, skippedMs: 4000 }), null);
  assert.equal(resolveRetainNotice({ ...base, manualNext: false }), null);
  assert.equal(resolveRetainNotice({ ...base, variant: "source" }), null);
});

test("an open merge follows its own result without selecting another job in the same room", () => {
  const output = (id) => ({ id: "session:" + id, tasks: [{ id, kind: "merge", state: "done" }] });
  const history = [output("other"), output("job:mine")];
  assert.equal(mergedSelection("task:job:mine", history), "session:job:mine");
  assert.equal(mergedSelection("task:missing", history), "task:missing");
  assert.equal(mergedSelection("session:original", history), "session:original");
  assert.equal(mergedSelection(null, history), null);
});
