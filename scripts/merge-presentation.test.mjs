import assert from "node:assert/strict";
import test from "node:test";
import { readFileSync } from "node:fs";
import {
  createStartingHandoffMemory,
  handoffSelection,
  mergedSelection,
  mergeRunKind,
  startingSelection,
  transitionSelection,
} from "../src/features/tasks/mergePresentation.ts";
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

test("starting placeholder handoff only follows a unique new active recording session in the same room", () => {
  const sessionRun = (id, overrides = {}) => ({
    id,
    room: { id: "room-1", platform: "bilibili" },
    mediaKind: "recording",
    state: "recording",
    stage: "recording",
    startedAt: 1000,
    endedAt: null,
    clips: [],
    tasks: [{ id: "record:" + id, kind: "record", state: "running", stage: "recording", sessionId: id.replace("session:", "") }],
    stages: [],
    ...overrides,
  });
  const starting = {
    id: "starting:room-1",
    room: { id: "room-1", platform: "bilibili" },
    mediaKind: "recording",
    state: "recording",
    stage: "starting",
    startedAt: 900,
    endedAt: null,
    clips: [],
    tasks: [{ id: "record:starting:room-1", kind: "record", state: "running", stage: "starting", sessionId: null }],
    stages: [],
  };
  const previousRuns = [starting];

  // 仍停留在开录中时保持选中当前占位。
  assert.equal(
    handoffSelection("starting:room-1", [starting], previousRuns),
    "starting:room-1",
  );
  // 新正式录制出现后切换到同房 session。
  const newSession = sessionRun("session:new-1");
  assert.equal(
    handoffSelection("starting:room-1", [newSession], previousRuns),
    "session:new-1",
  );
  assert.equal(startingSelection("starting:room-1", [newSession], previousRuns), "session:new-1");

  // 旧历史场次即使仍在列表里也不会被选中。
  const oldHistory = sessionRun("session:old", {
    state: "done",
    stage: "done",
    tasks: [{ id: "record:old", kind: "record", state: "done", stage: "done", sessionId: "old" }],
  });
  assert.equal(
    startingSelection("starting:room-1", [oldHistory], previousRuns),
    "starting:room-1",
  );
  // 另一房间的新录制不串场。
  const otherRoom = sessionRun("session:other-room", {
    room: { id: "room-2", platform: "bilibili" },
  });
  assert.equal(
    startingSelection("starting:room-1", [otherRoom], previousRuns),
    "starting:room-1",
  );
  // 快照之前就已存在的活动录制（例如旧一轮无关会话）不接管当前开录详情。
  const preexisting = sessionRun("session:before");
  assert.equal(
    startingSelection("starting:room-1", [preexisting], [starting, preexisting]),
    "starting:room-1",
  );
  // 同房同时出现多个新候选时无法唯一判定，宁可关闭也不猜测串场。
  const duplicateA = sessionRun("session:new-a");
  const duplicateB = sessionRun("session:new-b");
  assert.equal(
    startingSelection("starting:room-1", [duplicateA, duplicateB], previousRuns),
    "starting:room-1",
  );
  // 已有明确选中项（非 starting）时 handoff 保持原有合并/选择逻辑。
  assert.equal(
    handoffSelection("session:existing", [newSession], previousRuns),
    "session:existing",
  );
  assert.equal(handoffSelection("starting:room-1", [newSession], previousRuns), "session:new-1");
});


function frozenTransition(current, runs, previousRuns, memory) {
  const frozenMemory = Object.freeze({
    startingId: memory.startingId,
    candidates: Object.freeze([...memory.candidates]),
  });
  const frozenRuns = Object.freeze([...runs]);
  const frozenPrevious = Object.freeze([...previousRuns]);
  const first = transitionSelection(current, frozenRuns, frozenPrevious, frozenMemory);
  const second = transitionSelection(current, frozenRuns, frozenPrevious, frozenMemory);
  // 同一确认快照重复执行转移必须给出相同结果，且冻结的入参记忆不被修改。
  assert.deepEqual(second, first);
  assert.deepEqual(frozenMemory, {
    startingId: memory.startingId,
    candidates: [...memory.candidates],
  });
  return first;
}

test("starting handoff transition stays pure across DB-seen/formal overlap and drops stale memory", () => {
  const room = { id: "room-1", platform: "bilibili" };
  const starting = {
    id: "starting:room-1",
    room,
    mediaKind: "recording",
    state: "recording",
    stage: "starting",
    startedAt: 900,
    endedAt: null,
    clips: [],
    tasks: [
      {
        id: "record:starting:room-1",
        kind: "record",
        state: "running",
        stage: "starting",
        sessionId: null,
      },
    ],
    stages: [],
  };
  const oldSameRoom = {
    id: "session:old",
    room,
    mediaKind: "recording",
    state: "done",
    stage: "done",
    startedAt: 100,
    endedAt: 200,
    clips: [],
    tasks: [{ id: "record:old", kind: "record", state: "done", stage: "done", sessionId: "old" }],
    stages: [],
  };
  // DB 已建行但 active 尚未接管：有 recording 片段但未激活，也没有 running 录制任务。
  const dbSeenOnly = {
    id: "session:new-1",
    room,
    mediaKind: "recording",
    state: "recording",
    stage: "recording",
    startedAt: 950,
    endedAt: null,
    clips: [
      {
        sessionId: "new-1",
        clipIndex: 1,
        quality: "原画",
        videoWidth: null,
        videoHeight: null,
        status: "recording",
        active: false,
      },
    ],
    tasks: [],
    stages: [],
  };
  const formal = {
    ...dbSeenOnly,
    stage: "recording",
    clips: [{ ...dbSeenOnly.clips[0], active: true }],
    tasks: [
      {
        id: "record:new-1",
        kind: "record",
        state: "running",
        stage: "recording",
        sessionId: "new-1",
      },
    ],
  };
  const snapshot1 = [starting, oldSameRoom];
  let transition = frozenTransition(
    "starting:room-1",
    snapshot1,
    snapshot1,
    createStartingHandoffMemory(),
  );
  assert.equal(transition.selectedId, "starting:room-1");
  assert.deepEqual(transition.memory, { startingId: "starting:room-1", candidates: [] });

  // 重叠快照 1：占位与刚建库的会话同时出现，仍先停留在占位并记住新会话。
  const snapshot2 = [starting, oldSameRoom, dbSeenOnly];
  transition = frozenTransition(
    transition.selectedId,
    snapshot2,
    snapshot1,
    transition.memory,
  );
  assert.equal(transition.selectedId, "starting:room-1");
  assert.deepEqual(transition.memory, {
    startingId: "starting:room-1",
    candidates: ["session:new-1"],
  });

  // 重叠快照 2：正式接管后即使该会话已写入 previousRuns，也能安全切入正式详情。
  const snapshot3 = [formal, oldSameRoom, starting];
  transition = frozenTransition(
    transition.selectedId,
    snapshot3,
    snapshot2,
    transition.memory,
  );
  assert.equal(transition.selectedId, "session:new-1");
  assert.deepEqual(transition.memory, { startingId: null, candidates: [] });
  assert.equal(startingSelection("starting:room-1", snapshot3, snapshot2), "starting:room-1");

  // 占位消失的下一拍仍能按本次占位期间记下的唯一新会话兜底衔接。
  const overlap = [starting, oldSameRoom, dbSeenOnly];
  let overlapState = frozenTransition(
    "starting:room-1",
    overlap,
    [starting, oldSameRoom],
    createStartingHandoffMemory(),
  );
  assert.equal(overlapState.selectedId, "starting:room-1");
  assert.deepEqual(overlapState.memory.candidates, ["session:new-1"]);
  overlapState = frozenTransition(
    overlapState.selectedId,
    [formal, oldSameRoom],
    overlap,
    overlapState.memory,
  );
  assert.equal(overlapState.selectedId, "session:new-1");
  assert.deepEqual(overlapState.memory, { startingId: null, candidates: [] });

  // 旧场次始终不接管当前开录详情。
  const onlyOld = frozenTransition(
    "starting:room-1",
    [oldSameRoom],
    [starting, oldSameRoom],
    createStartingHandoffMemory(),
  );
  assert.equal(onlyOld.selectedId, "starting:room-1");
  assert.deepEqual(onlyOld.memory.candidates, []);

  // 占位消失且无候选后清理记忆，下一次同房开录不能复用上一轮候选。
  let reused = frozenTransition(
    "starting:room-1",
    [starting, dbSeenOnly],
    [starting],
    createStartingHandoffMemory(),
  );
  assert.deepEqual(reused.memory.candidates, ["session:new-1"]);
  reused = frozenTransition("starting:room-1", [], [starting, dbSeenOnly], reused.memory);
  assert.equal(reused.selectedId, "starting:room-1");
  assert.deepEqual(reused.memory, { startingId: null, candidates: [] });
  const nextAttempt = frozenTransition(
    "starting:room-1",
    [starting, formal],
    [starting, dbSeenOnly],
    reused.memory,
  );
  assert.equal(nextAttempt.selectedId, "starting:room-1");
  assert.deepEqual(nextAttempt.memory.candidates, []);
});

test("starting handoff drops failed retries, excludes preexisting formal runs and handles ambiguity purely", () => {
  const room = { id: "room-1", platform: "bilibili" };
  const starting = {
    id: "starting:room-1",
    room,
    state: "recording",
    stage: "starting",
    startedAt: 900,
    endedAt: null,
    clips: [],
    tasks: [
      {
        id: "record:starting:room-1",
        kind: "record",
        state: "running",
        stage: "starting",
        sessionId: null,
      },
    ],
    stages: [],
  };
  const recordingRun = (id, overrides = {}) => ({
    id: `session:${id}`,
    room,
    mediaKind: "recording",
    state: "recording",
    stage: "recording",
    startedAt: 950,
    endedAt: null,
    clips: [
      {
        sessionId: id,
        clipIndex: 1,
        quality: "原画",
        videoWidth: null,
        videoHeight: null,
        status: "recording",
        active: true,
      },
    ],
    tasks: [
      {
        id: `record:${id}`,
        kind: "record",
        state: "running",
        stage: "recording",
        sessionId: id,
      },
    ],
    stages: [],
    ...overrides,
  });
  const dbSeen = (id) =>
    recordingRun(id, {
      clips: [{ ...recordingRun(id).clips[0], active: false }],
      tasks: [],
    });

  // 试录候选 A 建库但未正式接管：先记住；随后失败线索必须被剔除。
  const trialA = dbSeen("trial-a");
  const failedA = recordingRun("trial-a", {
    state: "failed",
    stage: "failed",
    endedAt: 1_000,
    clips: [],
    tasks: [],
  });
  let transition = frozenTransition(
    "starting:room-1",
    [starting, trialA],
    [starting],
    createStartingHandoffMemory(),
  );
  assert.equal(transition.selectedId, "starting:room-1");
  assert.deepEqual(transition.memory.candidates, ["session:trial-a"]);
  transition = frozenTransition(
    transition.selectedId,
    [starting, failedA],
    [starting, trialA],
    transition.memory,
  );
  assert.equal(transition.selectedId, "starting:room-1");
  assert.deepEqual(transition.memory.candidates, []);

  // 试录候选 A 失败清理、B 正式接管：A 不在当前快照后不再参与，B 唯一可选。
  const onlyStarting = [starting];
  const withTrialA = [starting, dbSeen("trial-a")];
  let retry = frozenTransition(
    "starting:room-1",
    withTrialA,
    onlyStarting,
    createStartingHandoffMemory(),
  );
  const formalB = recordingRun("trial-b");
  retry = frozenTransition(
    retry.selectedId,
    [starting, formalB],
    withTrialA,
    retry.memory,
  );
  assert.equal(retry.selectedId, "session:trial-b");
  assert.deepEqual(retry.memory, { startingId: null, candidates: [] });

  // 同时出现两个正式候选时不猜测，等唯一后才接管。
  const formalA = recordingRun("trial-a");
  const duplicateFormalB = recordingRun("trial-b");
  const both = [starting, formalA, duplicateFormalB];
  let ambiguous = frozenTransition(
    "starting:room-1",
    both,
    [starting],
    createStartingHandoffMemory(),
  );
  assert.equal(ambiguous.selectedId, "starting:room-1");
  assert.deepEqual(ambiguous.memory.candidates, ["session:trial-a", "session:trial-b"]);
  ambiguous = frozenTransition(
    ambiguous.selectedId,
    [starting, duplicateFormalB],
    both,
    ambiguous.memory,
  );
  assert.equal(ambiguous.selectedId, "session:trial-b");
  assert.deepEqual(ambiguous.memory, { startingId: null, candidates: [] });

  // 已有正式场次即使仍在录制，只要在本次占位出现前就存在，不得被排除后的保护误选。
  const preexisting = recordingRun("old-formal");
  const keepExisting = frozenTransition(
    "starting:room-1",
    [starting, preexisting],
    [starting, preexisting],
    createStartingHandoffMemory(),
  );
  assert.equal(keepExisting.selectedId, "starting:room-1");
  assert.deepEqual(keepExisting.memory.candidates, []);
});

test("history pagination newly appearing old sessions and other-room runs are not remembered", () => {
  const room = { id: "room-1", platform: "bilibili" };
  const starting = {
    id: "starting:room-1",
    room,
    state: "recording",
    stage: "starting",
    startedAt: 900,
    endedAt: null,
    clips: [],
    tasks: [
      {
        id: "record:starting:room-1",
        kind: "record",
        state: "running",
        stage: "starting",
        sessionId: null,
      },
    ],
    stages: [],
  };
  const oldHistory = {
    id: "session:history-old",
    room,
    mediaKind: "recording",
    state: "done",
    stage: "done",
    startedAt: 100,
    endedAt: 200,
    clips: [],
    tasks: [
      {
        id: "record:history-old",
        kind: "record",
        state: "done",
        stage: "done",
        sessionId: "history-old",
      },
    ],
    stages: [],
  };
  const oldFailed = {
    ...oldHistory,
    id: "session:history-failed",
    state: "failed",
    stage: "failed",
    tasks: [
      {
        id: "record:history-failed",
        kind: "record",
        state: "failed",
        stage: "failed",
        sessionId: "history-failed",
      },
    ],
  };
  const otherRoomRecording = {
    ...oldHistory,
    id: "session:other",
    room: { id: "room-2", platform: "bilibili" },
    state: "recording",
    stage: "recording",
    clips: [
      {
        sessionId: "other",
        clipIndex: 1,
        quality: "原画",
        videoWidth: null,
        videoHeight: null,
        status: "recording",
        active: true,
      },
    ],
    tasks: [
      {
        id: "record:other",
        kind: "record",
        state: "running",
        stage: "recording",
        sessionId: "other",
      },
    ],
  };
  const transition = frozenTransition(
    "starting:room-1",
    [starting, otherRoomRecording, oldHistory, oldFailed],
    [starting],
    createStartingHandoffMemory(),
  );
  assert.equal(transition.selectedId, "starting:room-1");
  assert.deepEqual(transition.memory, { startingId: "starting:room-1", candidates: [] });
});
