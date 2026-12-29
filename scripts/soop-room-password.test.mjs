import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createInstance } from "i18next";
import { describeError } from "../src/lib/describeError.ts";
import { formatAppNotice } from "../src/lib/appNoticeFormat.ts";
import { formatViewFailure } from "../src/features/watch/playbackErrorText.ts";
import {
  formatSoopRoomPasswordError,
  isSoopRoomPasswordErrorCode,
  soopRoomPasswordDescriptionKey,
  soopRoomPasswordOutcomeWarningKey,
  soopRoomPasswordStatusCopyKey,
} from "../src/lib/soopRoomPassword.ts";

async function translator(lang) {
  const translation = JSON.parse(
    readFileSync(new URL(`../src/i18n/${lang}.json`, import.meta.url), "utf8"),
  );
  const i18n = createInstance();
  await i18n.init({ lng: lang, resources: { [lang]: { translation } } });
  return { translation, t: (key, params) => i18n.t(key, params) };
}

test("SOOP room password status, watchFirst copy, and outcome warnings cover all states", () => {
  assert.equal(soopRoomPasswordStatusCopyKey(undefined), null);
  assert.equal(soopRoomPasswordStatusCopyKey("none"), null);
  assert.equal(soopRoomPasswordStatusCopyKey("temporary"), "soop.roomTemporary");
  assert.equal(soopRoomPasswordStatusCopyKey("saved"), "soop.roomSaved");
  assert.equal(soopRoomPasswordStatusCopyKey("suspended"), "soop.roomSuspended");
  assert.equal(soopRoomPasswordStatusCopyKey("locked"), "soop.roomLocked");

  assert.equal(
    soopRoomPasswordDescriptionKey(true, { autoRecord: true, monitorPaused: false }),
    "soop.watchFirst",
  );
  assert.equal(
    soopRoomPasswordDescriptionKey(true, { autoRecord: true, monitorPaused: true }),
    "soop.roomHint",
  );
  assert.equal(
    soopRoomPasswordDescriptionKey(true, { autoRecord: false, monitorPaused: false }),
    "soop.roomHint",
  );
  assert.equal(
    soopRoomPasswordDescriptionKey(false, { autoRecord: true, monitorPaused: false }),
    "soop.roomHint",
  );

  assert.equal(soopRoomPasswordOutcomeWarningKey("ok"), null);
  assert.equal(soopRoomPasswordOutcomeWarningKey("temporary_only"), "soop.roomSaveFailed");
  assert.equal(soopRoomPasswordOutcomeWarningKey("cleanup_pending"), "soop.roomCleanupFailed");

  assert.equal(isSoopRoomPasswordErrorCode("soop_room_password"), true);
  assert.equal(isSoopRoomPasswordErrorCode("soop_room_password_invalid"), true);
  assert.equal(isSoopRoomPasswordErrorCode("soop_login"), false);
  assert.equal(isSoopRoomPasswordErrorCode(null), false);
});

test("SOOP -605 (missing password) and -607 (wrong password) have distinct localized copy inside and outside the modal", async () => {
  for (const lang of ["zh-CN", "en-US"]) {
    const { translation, t } = await translator(lang);

    // Outside modal (WatchPage / MonitorPage / background auto-record notice)
    assert.equal(
      describeError({ code: "soop_room_password" }, { t, lng: lang }),
      translation.soop.roomError,
    );
    assert.equal(
      describeError({ code: "soop_room_password_invalid" }, { t, lng: lang }),
      translation.soop.roomWrongPassword,
    );
    assert.notEqual(translation.soop.roomError, translation.soop.roomWrongPassword);

    const watchMissing = formatViewFailure("soop_room_password", "", t);
    const watchWrong = formatViewFailure("soop_room_password_invalid", "", t);
    assert.equal(watchMissing?.summary, translation.soop.roomError);
    assert.equal(watchWrong?.summary, translation.soop.roomWrongPassword);

    const noticeMissing = formatAppNotice(
      { kind: "soop_access", code: "soop_room_password", hostName: "Host", roomId: "r1" },
      t,
    );
    const noticeWrong = formatAppNotice(
      { kind: "soop_access", code: "soop_room_password_invalid", hostName: "Host", roomId: "r1" },
      t,
    );
    assert.equal(noticeMissing.body, translation.soop.roomError);
    assert.equal(noticeWrong.body, translation.soop.roomWrongPassword);

    // Inside SoopRoomPassword modal: -605 never tells user to "open room menu" while already in modal
    assert.equal(
      formatSoopRoomPasswordError({ code: "soop_room_password" }, t),
      translation.soop.roomPasswordRequired,
    );
    assert.equal(
      formatSoopRoomPasswordError({ code: "soop_room_password_invalid" }, t),
      translation.soop.roomWrongPassword,
    );
    assert.notEqual(translation.soop.roomPasswordRequired, translation.soop.roomError);
    assert.notEqual(translation.soop.roomPasswordRequired, translation.soop.roomWrongPassword);
  }
});

test("SoopRoomPassword dialog wires forget, resume refresh, and input clearing without exposing password", () => {
  const modal = readFileSync(
    new URL("../src/features/monitor/SoopRoomPassword.tsx", import.meta.url),
    "utf8",
  );
  assert.match(modal, /formatSoopRoomPasswordError/);
  assert.match(modal, /soopRoomPasswordDescriptionKey/);
  assert.match(modal, /soopRoomPasswordOutcomeWarningKey/);
  assert.match(modal, /soopRoomPasswordStatusCopyKey/);
  assert.match(modal, /if \(field\.current\) field\.current\.value = ""/);
  assert.match(modal, /if \(action === "resume"\)\s*\{\s*setStatus\(await soopRoomPasswordStatus\(room\.id\)/);
  assert.match(modal, /if \(action !== "forget"\) granted\?\.\(\)/);
  assert.match(modal, /status && status !== "none"/);

  const monitor = readFileSync(
    new URL("../src/features/monitor/MonitorPage.tsx", import.meta.url),
    "utf8",
  );
  const watch = readFileSync(
    new URL("../src/features/watch/WatchPage.tsx", import.meta.url),
    "utf8",
  );
  assert.match(monitor, /isSoopRoomPasswordErrorCode\(code\)/);
  assert.match(watch, /isSoopRoomPasswordErrorCode\(session\.errorCode\)/);
});
