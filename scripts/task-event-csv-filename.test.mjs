import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { taskEventCsvFilename } from "../src/features/tasks/taskEventCsvFilename.ts";

test("the event save dialog takes the local date when suggesting a CSV name", () => {
  const dialog = readFileSync(new URL("../src/features/tasks/TaskEventSearchDialog.tsx", import.meta.url), "utf8");
  assert.match(dialog, /return save\(\{\s*defaultPath: taskEventCsvFilename\(new Date\(\)\)/);
});

for (const [zone, cases] of Object.entries({
  "Asia/Shanghai": [
    ["2026-12-31T15:59:59.999Z", "2026-12-31"],
    ["2026-12-31T16:00:00.000Z", "2027-01-01"],
    ["2026-12-31T16:05:06.000Z", "2027-01-01"],
    ["2026-12-31T23:59:59.999Z", "2027-01-01"],
    ["2027-01-01T00:00:00.000Z", "2027-01-01"],
  ],
  "America/Los_Angeles": [
    ["2027-01-01T00:00:00.000Z", "2026-12-31"],
    ["2027-01-01T07:59:59.999Z", "2026-12-31"],
    ["2027-01-01T08:00:00.000Z", "2027-01-01"],
    ["2027-07-01T07:00:00.000Z", "2027-07-01"],
  ],
  "Asia/Kathmandu": [
    ["2028-02-28T18:15:00.000Z", "2028-02-29"],
    ["2028-02-29T18:15:00.000Z", "2028-03-01"],
  ],
})) {
  test(`event CSV filename follows local midnight in ${zone}`, (t) => {
    const originalZone = process.env.TZ;
    t.after(() => {
      if (originalZone === undefined) delete process.env.TZ;
      else process.env.TZ = originalZone;
    });
    process.env.TZ = zone;
    for (const [instant, day] of cases) {
      assert.equal(taskEventCsvFilename(new Date(instant)), `omnirec-events-${day}.csv`, instant);
    }
  });
}
