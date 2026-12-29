import test from "node:test";
import assert from "node:assert/strict";
import { soopSourceHint } from "../src/lib/soopSource.ts";

test("SOOP only describes confirmed candidates for the active quality", () => {
  const line = { name: "A", candidates: 1, sourceFormat: "hls" };
  const other = { ...line, name: "B" };
  for (const lines of [null, [], [{ ...line, candidates: 0 }], [{ ...line, unavailableReason: "unsupported_codec" }]]) {
    assert.equal(soopSourceHint("soop", lines), null);
  }
  assert.equal(soopSourceHint("soop", [line, { ...other, unavailableReason: "offline" }]), "soop.singleHls");
  assert.equal(soopSourceHint("soop", [line, other]), "soop.multipleLines");
  assert.equal(soopSourceHint("soop", [{ ...line, candidates: 2 }]), "soop.singleLine");
  assert.equal(soopSourceHint("soop", [{ ...line, sourceFormat: null }]), "soop.singleLine");
  for (const platform of ["bilibili", "douyu", "huya", "douyin"]) {
    assert.equal(soopSourceHint(platform, [line]), null);
  }
});
