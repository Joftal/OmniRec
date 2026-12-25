import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { collectStageLabelIssues } from "./task-stage-labels.mjs";

const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const presentationSource = read("../src/features/tasks/TaskPresentation.tsx");
const labelsSource = read("../src-tauri/src/labels.rs");
const zh = JSON.parse(read("../src/i18n/zh-CN.json"));
const en = JSON.parse(read("../src/i18n/en-US.json"));

test("task stage keys stay aligned with Rust bilingual labels and i18n copy", () => {
  const issues = collectStageLabelIssues({ presentationSource, labelsSource, zh, en });
  assert.deepEqual(issues, [], issues.join("\n"));
});

test("stage label consistency checker detects missing and differing mappings", () => {
  const miniPresentation = `export const STAGE_KEYS: Record<string, string> = {
  record: "tasks.stageRecord",
  checking_media: "tasks.stageCheckingMedia",
};`;
  const miniRust = `
pub const STAGE_LABELS: &[(&str, &str)] = &[
    ("record", "录制"),
];
pub const STAGE_LABELS_EN: &[(&str, &str)] = &[
    ("record", "Record"),
    ("checking_media", "Checking"),
];`;
  const miniZh = { tasks: { stageRecord: "录制", stageCheckingMedia: "检查录像" } };
  const miniEn = { tasks: { stageRecord: "Recording", stageCheckingMedia: "Checking recording" } };
  const issues = collectStageLabelIssues({
    presentationSource: miniPresentation,
    labelsSource: miniRust,
    zh: miniZh,
    en: miniEn,
  });
  assert.ok(issues.some((issue) => issue.includes("checking_media") && issue.includes("中文标签")));
  assert.ok(issues.some((issue) => issue.includes("record") && issue.includes("英文不一致")));
  assert.ok(issues.some((issue) => issue.includes("checking_media") && issue.includes("英文不一致")));
});
