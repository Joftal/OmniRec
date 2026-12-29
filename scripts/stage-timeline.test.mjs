import assert from "node:assert/strict";
import test from "node:test";
import { stageTimeline, stageTimeRange, timelineEventRows } from "../src/features/tasks/stageTimeline.ts";

const stage = (key, state = "done") => ({ key, state, detail: null, percent: null });
const task = (id, kind, startedAt, finishedAt, overrides = {}) => ({
  id, kind, startedAt, finishedAt, state: finishedAt == null ? "running" : "done", ...overrides,
});
const event = (id, taskId, kind, stage, at, state = "running") => ({
  id, taskId, kind, stage, state, at, percent: 91, message: "progress " + id,
});
const run = {
  id: "session:test", stage: "done", startedAt: 10, captureEndedAt: 50, endedAt: 2800,
  stages: ["record", "finalize", "post", "commit"].map((key) => stage(key)),
  tasks: [task("fin", "finalize", 50, 2700), task("post", "post", 60, 2500)],
};

test("SOOP 授权换段提示可检索且不替代缺失的录制开始时间", () => {
  const notice = event(7, "record:notice:x:soop_identity", "record", "recording", 33);
  const [record] = stageTimeline({ ...run, startedAt: null }, [notice], false, false);
  assert.equal(record.start, null);
  assert.equal(record.end, 50);
  assert.deepEqual(timelineEventRows([notice], false, 7), [notice]);
});

test("2,400 份进度合成四个阶段，加载旧页不改变任务时钟，检索只渲染命中事件", () => {
  const log = Array.from({ length: 2400 }, (_, i) => event(i + 1, "post", "post", "converting", 61 + i));
  for (const size of [200, 400, 2000]) {
    const page = log.slice(-size);
    const rows = stageTimeline(run, page, true, size > 200);
    assert.deepEqual(rows.map((r) => [r.stage.key, r.start, r.end]), [
      ["record", 10, 50], ["finalize", 50, 2700], ["post", 60, 2500], ["commit", null, null],
    ]);
    assert.deepEqual(rows[2].steps, ["taskDetail.stepConvert"]);
    assert.deepEqual(timelineEventRows(page, false, null), []);
    assert.deepEqual(timelineEventRows(page, false, 2200), size === 200 ? [] : [log[2199]]);
    assert.equal(timelineEventRows(page, true, 2200), page);
  }
});

test("交替的准备、校验、入库各保留一次，阶段独立于逐秒进度和消息", () => {
  const steps = ["preparing", "validating", "committing"];
  const events = Array.from({ length: 230 }, (_, i) => event(i, "post", "post", steps[i % 3], 61 + i));
  const rows = stageTimeline(run, events, false, false);
  assert.deepEqual(rows[2].steps, ["taskDetail.stepPrepare", "taskDetail.stepValidate", "tasks.stageCommit"]);
  assert.equal(rows[2].end, 2500);
  assert.equal(rows[3].start, null);
});

test("收尾内的入库以同作业下一次阶段变化为界，忽略并发任务和重复进度", () => {
  const steps = [
    event(1, "fin", "finalize", "commit", 2501),
    event(2, "post", "post", "done", 2502, "done"),
    event(3, "fin", "finalize", "commit", 2503),
    event(4, "fin", "finalize", "thumbnail", 2504),
  ];
  const commit = stageTimeline(run, steps, false, false)[3];
  assert.equal(commit.start, 2501);
  assert.equal(commit.end, 2504);
  assert.equal(stageTimeline(run, steps.slice(0, 3), false, false)[3].end, null);
});

test("失败的多片作业不互相覆盖，显示最近失败的片号和原因，重试后保留历史异常提示", () => {
  const a = task("a", "remux", 300, 400, { state: "failed", clipIndex: 2, message: "bad output" });
  const b = task("b", "post", 100, 200, { state: "failed", clipIndex: 1, message: "missing" });
  const [row] = stageTimeline({ ...run, stages: [stage("post", "failed")], tasks: [a, b] }, [], false, false);
  assert.deepEqual([row.start, row.end, row.failureCount, row.issueTask.clipIndex, row.issue],
    [100, 400, 2, 2, "bad output"]);
  const retried = stageTimeline(run, [event(1, "a", "remux", "failed", 400, "failed")], false, false)[2];
  assert.equal(retried.stage.state, "done");
  assert.equal(retried.issue, null);
  assert.equal(retried.hadFailure, true);
});

test("最新失败任务无原因时不借用其他分片或旧事件消息，最新空失败事件也不借用旧事件", () => {
  const clip2 = task("c2", "post", 100, 120, { state: "failed", clipIndex: 2, detail: "convert", message: "转封装失败：No space left on device" });
  const clip3 = task("c3", "post", 122, 124, { state: "failed", clipIndex: 3, detail: "custom", message: null });
  const events = [
    { id: 1, taskId: "c2", kind: "post", stage: "failed", state: "failed", at: 120, percent: null, message: "转封装失败：No space left on device" },
    { id: 2, taskId: "c3", kind: "post", stage: "failed", state: "failed", at: 124, percent: null, message: null },
  ];
  const [multi] = stageTimeline({ ...run, stages: [stage("post", "failed")], tasks: [clip2, clip3] }, events, false, false);
  assert.equal(multi.issueTask.id, "c3");
  assert.equal(multi.issueTask.clipIndex, 3);
  assert.equal(multi.issue, "");
  assert.equal(multi.failureCount, 2);

  // 仅有事件且最新失败事件为空时，不借用旧失败事件原因
  const [eventOnly] = stageTimeline({ ...run, stages: [stage("post", "failed")], tasks: [] }, events, false, false);
  assert.equal(eventOnly.issueTask, null);
  assert.equal(eventOnly.issue, null);
});

test("烧录阶段只从最新失败任务展示片号与原因，不混入组内另一片的错误", () => {
  const disk = "弹幕烧录失败：磁盘空间不足";
  const permission = "弹幕烧录失败：没有写入权限";
  const snapshot = { ...stage("burn", "failed"), detail: permission };
  const second = task("b2", "burn", 125, 150, { state: "failed", clipIndex: 2, message: disk });
  const third = task("b3", "burn", 100, 120, { state: "failed", clipIndex: 3, message: permission });
  for (const [tasks, clip, issue] of [
    [[third, second], 2, disk],
    [[second, third], 2, disk],
    [[second, { ...third, finishedAt: 160 }], 3, permission],
    [[third, { ...second, message: null }], 2, ""],
  ]) {
    const [row] = stageTimeline({ ...run, stages: [snapshot], tasks }, [], false, false);
    assert.deepEqual([row.issueTask.clipIndex, row.issue, row.failureCount], [clip, issue, 2]);
    assert.equal(row.stage.detail, null);
    assert.equal(snapshot.detail, permission);
  }
  const done = { ...stage("burn"), detail: "/recording/b3.danmaku.mp4" };
  const [row] = stageTimeline({ ...run, stages: [done], tasks: [] }, [], false, false);
  assert.equal(row.stage.detail, done.detail);
  assert.equal(row.issue, null);
});

test("正在重试的阶段不给出过期结束时间，排队任务不会被当作已开始处理", () => {
  const retry = task("retry", "post", 2510, null, { percent: 36, clipIndex: 3 });
  const active = { ...run, stages: [stage("post", "active")], tasks: [...run.tasks, retry] };
  const [row] = stageTimeline(active, [], false, false);
  assert.equal(row.current, retry);
  assert.equal(row.end, null);
  const queued = { ...retry, state: "queued", queuedAt: 2509 };
  const [waiting] = stageTimeline({ ...active, tasks: [queued] }, [], false, false);
  assert.equal(waiting.queued.queuedAt, 2509);
  assert.deepEqual([waiting.active, waiting.start, waiting.end], [false, null, null]);
});

test("不拿进度、收尾通知、历史缺失时的合成任务或跳过阶段推算时间", () => {
  const synthetic = task("post:x", "post", 50, 50, { sessionId: "x", queuedAt: null });
  const rows = stageTimeline({ ...run, tasks: [synthetic] }, [
    event(1, "old", "post", "converting", 100),
    event(2, "finalize:notice:x:internal", "finalize", "internal_repair", 101, "done"),
  ], false, false);
  for (const row of rows.slice(1)) assert.deepEqual([row.start, row.end], [null, null]);
  const [skipped] = stageTimeline({ ...run, stages: [stage("post", "skipped")] }, [], false, false);
  assert.deepEqual([skipped.start, skipped.end], [null, null]);
  const [record] = stageTimeline({ ...run, stage: "starting", stages: [stage("record", "active")] }, [], false, false);
  assert.deepEqual([record.start, record.end], [null, null]);
});

test("旧窗口不把中间进度当端点，完整终态和单独封面可补全", () => {
  const events = [
    event(1, "post", "post", "preparing", 60),
    event(2, "post", "post", "done", 100, "done"),
    event(3, "thumb", "thumbnail", "thumbnail", 110),
    event(4, "thumb", "thumbnail", "thumbnail", 115, "done"),
  ];
  const noTasks = { ...run, tasks: [] };
  const rows = stageTimeline(noTasks, events, false, false);
  assert.deepEqual([rows[2].start, rows[2].end], [60, 100]);
  assert.deepEqual([rows[4].stage.key, rows[4].start, rows[4].end], ["thumbnail", 110, 115]);
  const old = stageTimeline(noTasks, events, true, true)[2];
  assert.deepEqual([old.start, old.end], [null, null]);
});

test("独立合并、导出、烧录互不借用同一场的结束时间", () => {
  const merge = task("m", "merge", 200, 208);
  const [merged] = stageTimeline({
    ...run, id: "task:m", stages: [stage("merging")], tasks: [merge],
  }, [], false, false);
  assert.deepEqual([merged.start, merged.end], [200, 208]);
  const rows = stageTimeline({
    ...run, stages: [...run.stages, stage("burn")],
    tasks: [...run.tasks, task("b", "burn", 2700, 2720), task("e", "danmaku", 2790, 2800)],
  }, [], false, false);
  assert.deepEqual(rows.slice(-2).map((r) => [r.stage.key, r.start, r.end]),
    [["burn", 2700, 2720], ["exporting", 2790, 2800]]);
});

test("实际先入库后烧录时按时刻排序，未知阶段留在原位", () => {
  const rows = stageTimeline({
    ...run,
    stages: [stage("record"), stage("finalize"), stage("post"), stage("burn", "failed"), stage("commit")],
    tasks: [task("fin", "finalize", 50, 80), task("b", "burn", 81, 95, { state: "failed" })],
  }, [
    event(1, "fin", "finalize", "commit", 70),
    event(2, "fin", "finalize", "thumbnail", 72),
  ], false, false);
  assert.deepEqual(rows.map((row) => row.stage.key), ["record", "finalize", "post", "commit", "burn"]);
});

test("本地跨日显示日期，运行中固定为至今，缺少边界时不制造时间", () => {
  const start = new Date(2026, 11, 31, 23, 59, 50).getTime() / 1000;
  const t = (k) => ({ "taskDetail.untilNow": "至今", "tasks.detailStarted": "开始", "tasks.detailEnded": "结束" })[k];
  const range = (a, b, active = false) => stageTimeRange({ start: a, end: b, active }, start, t);
  assert.equal(range(start, start + 5), "23:59:50 – 23:59:55");
  assert.equal(range(start, start + 20), "2026-12-31 23:59:50 – 2027-01-01 00:00:10");
  assert.equal(range(start, null, true), "23:59:50 – 至今");
  assert.equal(range(start, null), "开始 23:59:50");
  assert.equal(range(null, start), "结束 23:59:50");
  assert.equal(range(null, null), "—");
});

test("同一片再次导出，旧字幕成功不能盖过新尝试的进行中、排队或失败", () => {
  const previous = task("first", "danmaku", 75, 76, { sessionId: "a" });
  const next = task("second", "danmaku", 80, 83, { sessionId: "a", message: "Permission denied", state: "failed" });
  const exp = (tasks, events = []) => stageTimeline({ ...run, stages: [], tasks }, events, false, false)[0];
  for (const tasks of [[previous, next], [next, previous], [previous, { ...next, startedAt: 75, finishedAt: 76 }]]) {
    const row = exp(tasks);
    assert.equal(row.stage.state, "failed");
    assert.equal(row.issueTask?.id, "second");
    assert.equal(row.issue, next.message);
    assert.equal(row.end, tasks.find((item) => item.id === "second").finishedAt);
  }
  const active = { ...next, state: "running", finishedAt: null, percent: 25 };
  const processing = exp([previous, active]);
  assert.deepEqual([processing.active, processing.start, processing.end], [true, 80, null]);
  const queued = exp([previous, { ...active, state: "queued", queuedAt: 78 }]);
  assert.deepEqual([queued.queued?.id, queued.active, queued.start, queued.end], ["second", false, null, null]);
  const recovered = exp([previous, task("last", "danmaku", 92, 93, { sessionId: "a" })],
    [event(2, "second", "danmaku", "failed", 83, "failed")]);
  assert.deepEqual([recovered.stage.state, recovered.start, recovered.end, recovered.hadFailure], ["done", 92, 93, true]);
  const other = task("other", "danmaku", 88, 89, { sessionId: "b" });
  const mixed = exp([previous, next, other]);
  assert.equal(mixed.stage.state, "partial");
  assert.equal(mixed.issueTask?.id, next.id);
});

test("同秒多片失败按同一次终态的真实事件 ID 判断，证据不全时不选片", () => {
  for (const kind of ["post", "burn"]) {
    const a = task("a", kind, 60, 80, { state: "failed", message: "disk", clipIndex: 2 });
    const b = task("b", kind, 70, 80, { state: "failed", message: "permission", clipIndex: 3 });
    const ea = event(56, "a", kind, "failed", 80, "failed");
    const eb = event(58, "b", kind, "failed", 80, "failed");
    const row = (tasks, events, pinned = false) =>
      stageTimeline({ ...run, stages: [stage(kind, "failed")], tasks }, events, true, pinned)[0];
    for (const tasks of [[a, b], [b, a]]) {
      const latest = row(tasks, [eb, ea, { ...ea, id: 63, state: "running" }]);
      assert.equal(latest.issueTask?.id, "b");
      assert.equal(latest.issue, "permission");
      assert.equal(row(tasks, [eb, { ...ea, id: 61 }]).issueTask?.id, "a");
      for (const ev of [[], [ea], [eb, { ...ea, at: 79 }], [ea, { ...eb, taskId: "old" }]]) {
        const missing = row(tasks, ev);
        assert.equal(missing.issueTask, null);
        assert.equal(missing.issue, null);
        assert.equal(missing.failureCount, 2);
      }
    }
    const old = { ...a, finishedAt: 70 };
    assert.equal(row([old, b], [ea, eb], true).issueTask?.id, "b");
  }
});
