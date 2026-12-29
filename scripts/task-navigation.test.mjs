import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { createTabNavigator } from "../src/lib/tabNavigation.ts";
import { removeSettingsUndoKeys } from "../src/features/settings/settingsUndo.ts";
import {
  createSettingsEditJournal,
  createSettingsSaveFlow,
} from "../src/features/settings/settingsSaveFlow.ts";
import { createSettingsConfirmationTracker } from "../src/features/settings/settingsConfirmation.ts";
import {
  hasPendingSettingsDraft,
  parseSettingsBaseline,
} from "../src/features/settings/settingsDraft.ts";

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function settle() {
  for (let index = 0; index < 8; index += 1) await Promise.resolve();
}

const saved = (count = 1, hasPendingDraft = false) => ({
  ok: true,
  undo: { count },
  hasPendingDraft,
});

function makeHarness(overrides = {}) {
  const state = {
    tab: overrides.tab ?? "tasks",
    roomFiles: overrides.roomFiles ?? null,
    dirty: overrides.dirty ?? false,
    undo: overrides.undo ?? null,
    mounted: overrides.mounted ?? true,
    rooms: overrides.rooms ?? [{ room: { id: "room-1", title: "Room One" } }],
    removed: overrides.removed ?? [],
    saves: 0,
    saveImpl: overrides.saveImpl ?? (async () => saved()),
    listRoomsImpl: overrides.listRoomsImpl ?? null,
    listRemovedImpl: overrides.listRemovedImpl ?? null,
    savedUndos: [],
    undoNotices: 0,
    pendingDrafts: [],
    roomFilesSets: [],
    tabs: [],
    errors: [],
    missing: 0,
    preloads: 0,
    cleanNotices: 0,
    cleanImpl: overrides.cleanImpl ?? null,
    filterUndo: overrides.filterUndo ?? null,
    seq: { current: 0 },
  };
  state.cleanImpl ??= () => {
    state.dirty = false;
  };
  state.listRoomsImpl ??= async () => state.rooms;
  state.listRemovedImpl ??= async () => state.removed;
  const navigator = createTabNavigator({
    navSeq: state.seq,
    isMounted: () => state.mounted,
    getTab: () => state.tab,
    getRoomFiles: () => state.roomFiles,
    getSettingsDirty: () => state.dirty,
    saveSettings: () => {
      state.saves += 1;
      return state.saveImpl();
    },
    onSettingsSaved: (undo, pendingDraft) => {
      if (pendingDraft) {
        state.dirty = true;
        state.pendingDrafts.push({ undo, pendingDraft });
        return;
      }
      state.dirty = false;
      state.savedUndos.push(undo);
      if (undo && undo.count > 0) {
        state.undo = undo;
        state.undoNotices += 1;
      }
    },
    onSettingsClean: () => {
      state.cleanNotices += 1;
      state.cleanImpl();
    },
    ...(state.filterUndo ? { filterUndo: state.filterUndo } : {}),
    clearSettingsUndo: () => {
      state.undo = null;
    },
    setTab: (tab) => {
      state.tabs.push(tab);
      state.tab = tab;
    },
    setRoomFiles: (room) => {
      state.roomFilesSets.push(room);
      state.roomFiles = room;
    },
    preloadFilesPage: () => {
      state.preloads += 1;
    },
    listRooms: () => state.listRoomsImpl(),
    listRemovedRooms: () => state.listRemovedImpl(),
    onMissingRoomFiles: () => {
      state.missing += 1;
    },
    onError: (error) => {
      state.errors.push(error);
    },
  });
  return { state, navigator };
}

test("notification file action uses latest settings state and saves once before opening a normal or removed room", async () => {
  for (const branch of ["normal", "removed"]) {
    const pendingSave = deferred();
    const harness = makeHarness({
      tab: "settings",
      dirty: true,
      rooms: branch === "normal" ? [{ room: { id: "room-1", title: "Normal Room" } }] : [],
      removed: branch === "removed" ? [{ room: { id: "room-1", title: "Removed Room" } }] : [],
      saveImpl: () => pendingSave.promise,
    });
    const { state, navigator } = harness;
    // Toast action created earlier while on tasks keeps this function reference; clicking on settings reads live refs.
    const openFiles = navigator.openTaskRoomFiles;
    let done = false;
    const run = openFiles("room-1").then(() => {
      done = true;
    });
    await settle();
    assert.equal(done, false);
    assert.equal(state.saves, 1);
    assert.equal(navigator.leaveGuard.isSaving(), true);
    assert.equal(state.roomFilesSets.length, 0, `${branch}: no subpage before save succeeds`);
    assert.deepEqual(state.tabs, [], `${branch}: no page switch before save succeeds`);
    assert.equal(state.tab, "settings");
    pendingSave.resolve(saved(1));
    await run;
    assert.equal(navigator.leaveGuard.isSaving(), false);
    assert.equal(state.dirty, false);
    assert.equal(state.undo?.count, 1);
    assert.equal(state.roomFiles?.id, "room-1");
    assert.equal(state.roomFiles?.title, branch === "normal" ? "Normal Room" : "Removed Room");
    assert.deepEqual(state.tabs, ["monitor"]);
    assert.equal(state.tab, "monitor");
    assert.equal(state.missing, 0);
    assert.equal(state.errors.length, 0);
  }
});

test("clean settings opens room files without saving, and dirty settings rejects missing rooms without saving", async () => {
  const clean = makeHarness({ tab: "settings", dirty: false });
  await clean.navigator.openTaskRoomFiles("room-1");
  assert.equal(clean.state.saves, 0);
  assert.equal(clean.state.roomFiles?.id, "room-1");
  assert.equal(clean.state.tab, "monitor");

  const missing = makeHarness({
    tab: "settings",
    dirty: true,
    rooms: [],
    removed: [],
  });
  await missing.navigator.openTaskRoomFiles("gone");
  assert.equal(missing.state.saves, 0, "missing room must not trigger a settings save");
  assert.equal(missing.state.missing, 1);
  assert.equal(missing.state.roomFiles, null);
  assert.equal(missing.state.tab, "settings");
  assert.equal(missing.state.dirty, true);
});

test("settings save failure or exception keeps the page, draft and no room subpage, then allows retry", async () => {
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: async () => ({ ok: false, undo: null, hasPendingDraft: true }),
  });

  await harness.navigator.openTaskRoomFiles("room-1");
  assert.equal(harness.state.saves, 1);
  assert.equal(harness.navigator.leaveGuard.isSaving(), false);
  assert.equal(harness.state.dirty, true);
  assert.equal(harness.state.tab, "settings");
  assert.equal(harness.state.roomFiles, null);
  assert.equal(harness.state.roomFilesSets.length, 0);
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.undo, null);
  assert.equal(harness.state.errors.length, 0, "normal save failure is notified by SettingsView, not guard");

  const failure = new Error("save exploded");
  harness.state.saveImpl = async () => {
    throw failure;
  };
  await harness.navigator.openTaskRoomFiles("room-1");
  assert.equal(harness.state.saves, 2);
  assert.equal(harness.state.errors[0], failure);
  assert.equal(harness.state.tab, "settings");
  assert.equal(harness.state.roomFiles, null);
  assert.equal(harness.state.dirty, true);

  harness.state.saveImpl = async () => saved(1);
  await harness.navigator.openTaskRoomFiles("room-1");
  assert.equal(harness.state.saves, 3);
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo?.count, 1);
  assert.equal(harness.state.roomFiles?.id, "room-1");
  assert.deepEqual(harness.state.tabs, ["monitor"]);
});

test("new draft edits made during save block leaving and keep dirty state until a later save succeeds", async () => {
  for (const action of ["tab", "files"]) {
    const pendingSave = deferred();
    const harness = makeHarness({
      tab: "settings",
      dirty: true,
      saveImpl: () => pendingSave.promise,
    });
    const run =
      action === "tab"
        ? harness.navigator.requestTab("tasks")
        : harness.navigator.openTaskRoomFiles("room-1");
    await settle();
    assert.equal(harness.state.saves, 1);
    // SettingsView reports save succeeded but a newer draft revision appeared during save.
    pendingSave.resolve(saved(1, true));
    await run;
    assert.equal(harness.state.tab, "settings", `${action}: pending draft keeps settings page`);
    assert.deepEqual(harness.state.tabs, [], `${action}: no navigation on pending draft`);
    assert.equal(harness.state.roomFiles, null, `${action}: no monitor subpage on pending draft`);
    assert.equal(harness.state.roomFilesSets.length, 0);
    assert.equal(harness.state.dirty, true, `${action}: dirty preserved for new draft`);
    assert.equal(harness.state.undo, null, `${action}: no leave-undo snapshot while staying`);
    assert.equal(harness.state.pendingDrafts.length, 1);

    // The next leave saves the newer draft cleanly (no pending draft), then navigates.
    harness.state.saveImpl = async () => saved(2);
    const retry =
      action === "tab"
        ? harness.navigator.requestTab("tasks")
        : harness.navigator.openTaskRoomFiles("room-1");
    await retry;
    assert.equal(harness.state.dirty, false);
    assert.equal(harness.state.undo?.count, 2);
    if (action === "tab") {
      assert.equal(harness.state.tab, "tasks");
    } else {
      assert.equal(harness.state.tab, "monitor");
      assert.equal(harness.state.roomFiles?.id, "room-1");
    }
  }
});

test("navigation while reading room files supersedes the notification action without stealing the page", async () => {
  const rooms = deferred();
  const save = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    listRoomsImpl: () => rooms.promise,
    saveImpl: () => save.promise,
  });
  const notifyRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  assert.equal(harness.state.saves, 0);
  // User clicks another tab while the notification request is still reading rooms.
  const tabRun = harness.navigator.requestTab("tasks");
  await settle();
  assert.equal(harness.state.saves, 1);
  rooms.resolve([{ room: { id: "room-1", title: "Room" } }]);
  await settle();
  assert.equal(harness.navigator.leaveGuard.isSaving(), true);
  save.resolve(saved(1));
  await Promise.all([notifyRun, tabRun]);
  assert.equal(harness.state.saves, 1);
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo?.count, 1);
  assert.deepEqual(harness.state.tabs, ["tasks"]);
  assert.equal(harness.state.tab, "tasks");
  assert.equal(harness.state.roomFiles, null, "late notification result must not open a monitor subpage");
  assert.equal(harness.state.roomFilesSets.length, 0);
});

test("navigation during settings save shares one save and the latest navigation wins without subpage leak", async () => {
  const save = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
  });
  const notifyRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  assert.equal(harness.state.saves, 1);
  const tabRun = harness.navigator.requestTab("watch");
  await settle();
  assert.equal(harness.state.saves, 1, "second navigation must share the in-flight save");
  save.resolve(saved(2));
  await Promise.all([notifyRun, tabRun]);
  assert.equal(harness.state.saves, 1);
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo?.count, 2);
  assert.deepEqual(harness.state.tabs, ["watch"]);
  assert.equal(harness.state.tab, "watch");
  assert.equal(harness.state.roomFiles, null);
  assert.equal(harness.state.roomFilesSets.length, 0, "old notification jump must not set roomFiles after being superseded");
});

test("concurrent waiters on one rejected save report the error once and stale requests stay silent", async () => {
  const save = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
  });
  const notifyRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  const firstTab = harness.navigator.requestTab("watch");
  const secondTab = harness.navigator.requestTab("tasks");
  await settle();
  assert.equal(harness.state.saves, 1);
  const rejection = new Error("settings IPC rejected");
  save.reject(rejection);
  await Promise.all([notifyRun, firstTab, secondTab]);
  assert.equal(harness.state.errors.length, 1, "one rejected shared save reports exactly one error");
  assert.equal(harness.state.errors[0], rejection);
  assert.equal(harness.state.tab, "settings");
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.roomFiles, null);
  assert.equal(harness.state.dirty, true);

  // Synchronous throw from the registered save handler also reports exactly once and stays.
  const throwHarness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => {
      throw rejection;
    },
  });
  await throwHarness.navigator.openTaskRoomFiles("room-1");
  assert.equal(throwHarness.state.errors.length, 1);
  assert.equal(throwHarness.state.errors[0], rejection);
  assert.equal(throwHarness.state.tab, "settings");
});

test("repeated notification clicks while saving dedupe the save and apply only the latest navigation once", async () => {
  const save = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
  });
  const first = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  const second = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  assert.equal(harness.state.saves, 1);
  save.resolve(saved(1));
  await Promise.all([first, second]);
  assert.equal(harness.state.saves, 1);
  assert.equal(harness.state.roomFilesSets.length, 1);
  assert.equal(harness.state.roomFiles?.id, "room-1");
  assert.deepEqual(harness.state.tabs, ["monitor"]);
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo?.count, 1);
});

test("SOOP room notice commits its selection only after the current navigation is accepted", async () => {
  const save = deferred();
  const h = makeHarness({ tab: "settings", dirty: true, saveImpl: () => save.promise });
  const selected = [];
  const pending = h.navigator.requestTab("monitor", () => selected.push("stale"));
  await settle();
  const current = h.navigator.requestTab("monitor", () => selected.push("current"));
  assert.deepEqual(selected, []);
  save.resolve(saved(1));
  await Promise.all([pending, current]);
  assert.deepEqual(selected, ["current"]);
  await h.navigator.requestTab("monitor", () => selected.push("next"));
  assert.deepEqual(selected, ["current", "next"]);
  const failed = makeHarness({ tab: "settings", dirty: true, saveImpl: () => null });
  await failed.navigator.requestTab("monitor", () => selected.push("blocked"));
  assert.deepEqual(selected, ["current", "next"]);
});

test("repeated tab clicks during saving keep the latest target and save once", async () => {
  const save = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
  });
  const first = harness.navigator.requestTab("watch");
  await settle();
  const second = harness.navigator.requestTab("tasks");
  await settle();
  assert.equal(harness.state.saves, 1);
  save.resolve(saved(3));
  await Promise.all([first, second]);
  assert.equal(harness.state.saves, 1);
  assert.deepEqual(harness.state.tabs, ["tasks"]);
  assert.equal(harness.state.tab, "tasks");
  assert.equal(harness.state.undo?.count, 3);
});

test("unmount during room read or settings save never navigates, sets roomFiles or reports to the dead UI", async () => {
  const rooms = deferred();
  const readHarness = makeHarness({
    tab: "settings",
    dirty: true,
    listRoomsImpl: () => rooms.promise,
  });
  const readRun = readHarness.navigator.openTaskRoomFiles("room-1");
  await settle();
  readHarness.state.mounted = false;
  rooms.resolve([{ room: { id: "room-1", title: "Room" } }]);
  await readRun;
  assert.equal(readHarness.state.saves, 0);
  assert.equal(readHarness.state.tab, "settings");
  assert.equal(readHarness.state.roomFilesSets.length, 0);
  assert.equal(readHarness.state.tabs.length, 0);

  const save = deferred();
  const saveHarness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
  });
  const saveRun = saveHarness.navigator.openTaskRoomFiles("room-1");
  await settle();
  assert.equal(saveHarness.state.saves, 1);
  saveHarness.state.mounted = false;
  save.resolve(saved(1));
  await saveRun;
  assert.equal(saveHarness.state.roomFilesSets.length, 0);
  assert.equal(saveHarness.state.tabs.length, 0);
  assert.equal(saveHarness.state.tab, "settings");
  assert.equal(saveHarness.state.errors.length, 0);
  assert.equal(saveHarness.state.undo, null, "unmounted save must not publish leave undo");
  assert.equal(saveHarness.state.undoNotices, 0);
  assert.equal(saveHarness.state.savedUndos.length, 0, "unmounted UI must not receive settings saved callbacks");
});

test("room read errors only notify while the navigation is still current", async () => {
  const error = new Error("rooms failed");
  const harness = makeHarness({
    tab: "tasks",
    listRoomsImpl: async () => {
      throw error;
    },
  });
  await harness.navigator.openTaskRoomFiles("room-1");
  assert.equal(harness.state.errors[0], error);
  assert.equal(harness.state.tab, "tasks");
  assert.equal(harness.state.roomFiles, null);

  const staleHarness = makeHarness({
    tab: "tasks",
    listRoomsImpl: async () => {
      staleHarness.state.tab = "watch";
      staleHarness.state.seq.current += 1;
      throw error;
    },
  });
  await staleHarness.navigator.openTaskRoomFiles("room-1");
  assert.equal(staleHarness.state.errors.length, 0);
});

test("same-tab monitor return or closing room files cancels slow subpage navigation", async () => {
  const rooms = deferred();
  const harness = makeHarness({
    tab: "monitor",
    roomFiles: { id: "room-2", title: "Current subpage" },
    rooms: [],
    removed: [],
    listRoomsImpl: () => rooms.promise,
  });
  const slow = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  // Clicking the already-active monitor tab returns to the root list and invalidates the slow query.
  await harness.navigator.requestTab("monitor");
  assert.equal(harness.state.roomFiles, null);
  assert.deepEqual(harness.state.tabs, []);
  rooms.resolve([{ room: { id: "room-1", title: "Late room" } }]);
  await slow;
  assert.equal(harness.state.roomFiles, null, "slow query must not reopen a monitor subpage after same-tab root return");
  assert.equal(harness.state.roomFilesSets.length, 1);

  // The App close-room-files path also advances the navigation sequence and clears the cached ref.
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  const closeStart = app.indexOf("const closeRoomFiles = useCallback");
  const closeEnd = app.indexOf("}, []);", closeStart);
  assert.ok(closeStart > 0 && closeEnd > closeStart);
  const closeBody = app.slice(closeStart, closeEnd);
  assert.match(closeBody, /nextRequestSeq\(taskNavigationSeq\);/);
  assert.match(closeBody, /roomFilesRef\.current = null;/);
  assert.match(closeBody, /setRoomFiles\(null\);/);
  assert.match(app, /onClose=\{closeRoomFiles\}/);
});

test("requestTab keeps same-tab monitor root reset, clears room subpage and undo scope correctly", async () => {
  const harness = makeHarness({
    tab: "monitor",
    roomFiles: { id: "room-1" },
  });
  await harness.navigator.requestTab("monitor");
  assert.equal(harness.state.roomFiles, null);
  assert.deepEqual(harness.state.tabs, []);

  harness.state.roomFiles = { id: "room-2" };
  await harness.navigator.requestTab("tasks");
  assert.equal(harness.state.roomFiles, null);
  assert.deepEqual(harness.state.tabs, ["tasks"]);

  harness.state.tab = "tasks";
  harness.state.undo = { count: 1 };
  await harness.navigator.requestTab("settings");
  assert.equal(harness.state.undo, null);
  assert.deepEqual(harness.state.tabs, ["tasks", "settings"]);

  const zeroUndo = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: async () => saved(0),
  });
  await zeroUndo.navigator.requestTab("tasks");
  assert.equal(zeroUndo.state.dirty, false);
  assert.equal(zeroUndo.state.undo, null);
  assert.deepEqual(zeroUndo.state.tabs, ["tasks"]);

  const failed = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: async () => ({ ok: false, undo: null, hasPendingDraft: true }),
  });
  await failed.navigator.requestTab("watch");
  assert.equal(failed.state.tab, "settings");
  assert.equal(failed.state.dirty, true);
  assert.deepEqual(failed.state.tabs, []);
});

test("loaded clean save allows leaving once without undo notice", async () => {
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: async () => ({ ok: true, undo: null, hasPendingDraft: false }),
  });
  await harness.navigator.requestTab("tasks");
  assert.equal(harness.state.saves, 1);
  assert.equal(harness.state.tab, "tasks");
  assert.deepEqual(harness.state.tabs, ["tasks"]);
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo, null);
  assert.equal(harness.state.undoNotices, 0);
  assert.equal(harness.state.pendingDrafts.length, 0);
});

test("dirty cleared before proxy runtime reply still shares in-flight save and only the latest click navigates", async () => {
  const save = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
  });
  const first = harness.navigator.requestTab("watch");
  await settle();
  assert.equal(harness.state.saves, 1);
  assert.equal(harness.navigator.leaveGuard.isSaving(), true);
  // React can report the new baseline clean while the save promise still waits on proxyRuntime().
  harness.state.dirty = false;
  const second = harness.navigator.requestTab("tasks");
  await settle();
  assert.equal(harness.state.saves, 1, "clean-looking state must still join the in-flight save");
  assert.deepEqual(harness.state.tabs, [], "must not leave settings while shared save is pending");
  assert.equal(harness.state.tab, "settings");
  const third = harness.navigator.requestTab("monitor");
  await settle();
  assert.equal(harness.state.saves, 1);
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.tab, "settings");

  save.resolve(saved(2));
  await Promise.all([first, second, third]);
  await settle();
  assert.equal(harness.state.saves, 1);
  assert.deepEqual(harness.state.tabs, ["monitor"]);
  assert.equal(harness.state.tab, "monitor");
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo?.count, 2);
  assert.equal(harness.state.undoNotices, 1);
  assert.equal(harness.state.savedUndos.length, 1);
});

test("notification file navigation and tab navigation share in-flight save even after dirty clears early", async () => {
  const save = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
  });
  const filesRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  assert.equal(harness.state.saves, 1);
  harness.state.dirty = false;
  const tabRun = harness.navigator.requestTab("watch");
  await settle();
  assert.equal(harness.state.saves, 1);
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.roomFiles, null);
  assert.equal(harness.state.roomFilesSets.length, 0);

  save.resolve(saved(4));
  await Promise.all([filesRun, tabRun]);
  await settle();
  assert.equal(harness.state.saves, 1);
  assert.deepEqual(harness.state.tabs, ["watch"]);
  assert.equal(harness.state.tab, "watch");
  assert.equal(harness.state.roomFiles, null, "superseded notification must not leak a subpage");
  assert.equal(harness.state.roomFilesSets.length, 0);
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo?.count, 4);
  assert.equal(harness.state.undoNotices, 1);
});

test("stale navigation staying in a settings subpage clears dirty without publishing leave undo", async () => {
  for (const action of ["tab", "files"]) {
    const save = deferred();
    const harness = makeHarness({
      tab: "settings",
      dirty: true,
      saveImpl: () => save.promise,
    });
    const run =
      action === "tab"
        ? harness.navigator.requestTab("watch")
        : harness.navigator.openTaskRoomFiles("room-1");
    await settle();
    assert.equal(harness.state.saves, 1, action);
    // FFmpeg/proxy alert opens a settings subpage: tab stays settings, navigation seq becomes stale.
    harness.state.seq.current += 1;
    save.resolve(saved(3));
    await run;
    await settle();
    assert.equal(harness.state.tab, "settings", `${action}: old navigation must stay in settings`);
    assert.deepEqual(harness.state.tabs, [], `${action}: no page switch`);
    assert.equal(harness.state.roomFiles, null, `${action}: no monitor subpage`);
    assert.equal(harness.state.roomFilesSets.length, 0);
    assert.equal(harness.state.dirty, false, `${action}: successful save clears dirty`);
    assert.equal(harness.state.undo, null, `${action}: no leave undo while staying`);
    assert.equal(harness.state.undoNotices, 0, `${action}: no leave undo notification`);
    assert.equal(harness.state.pendingDrafts.length, 0);

    // The saved baseline is clean, so a later real leave no longer saves or undoes.
    await harness.navigator.requestTab("tasks");
    assert.equal(harness.state.saves, 1);
    assert.deepEqual(harness.state.tabs, ["tasks"]);
    assert.equal(harness.state.undo, null);
    assert.equal(harness.state.undoNotices, 0);
  }
});

test("same-tab cancellation during save stays in settings without leave undo", async () => {
  const save = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
  });
  const run = harness.navigator.requestTab("watch");
  await settle();
  assert.equal(harness.state.saves, 1);
  await harness.navigator.requestTab("settings");
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.tab, "settings");
  save.resolve(saved(5));
  await run;
  await settle();
  assert.equal(harness.state.tab, "settings");
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo, null);
  assert.equal(harness.state.undoNotices, 0);
});

test("clean settings tab leaves directly without save, including an initial failed empty load", async () => {
  const harness = makeHarness({ tab: "settings", dirty: false });
  await harness.navigator.requestTab("tasks");
  assert.equal(harness.state.saves, 0);
  assert.deepEqual(harness.state.tabs, ["tasks"]);
  assert.equal(harness.state.tab, "tasks");
  assert.equal(harness.state.undo, null);
  assert.equal(harness.state.undoNotices, 0);
});

test("tab save completes first while a newer notification room query is slow: final leave publishes exactly one undo", async () => {
  const save = deferred();
  const rooms = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
    listRoomsImpl: () => rooms.promise,
  });
  const tabRun = harness.navigator.requestTab("monitor");
  await settle();
  assert.equal(harness.state.saves, 1);
  const filesRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  // Save resolves before listRooms: the original tab navigation is superseded, so the result is held
  // for the still-pending notification navigation instead of clearing dirty without publishing undo.
  save.resolve(saved(3));
  await tabRun;
  assert.equal(harness.state.dirty, false, "saved clean state is recorded immediately");
  assert.equal(harness.state.cleanNotices, 1);
  assert.deepEqual(harness.state.tabs, [], "old tab navigation must not leave before newer nav settles");
  assert.equal(harness.state.tab, "settings");
  assert.equal(harness.state.undo, null);
  assert.equal(harness.state.undoNotices, 0);
  assert.equal(harness.state.savedUndos.length, 0);
  assert.equal(harness.navigator.leaveGuard.isSaving(), false);

  rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
  await filesRun;
  await settle();
  assert.equal(harness.state.saves, 1, "the saved result is reused, not saved twice");
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo?.count, 3);
  assert.equal(harness.state.undoNotices, 1);
  assert.equal(harness.state.savedUndos.length, 1);
  assert.equal(harness.state.savedUndos[0]?.count, 3);
  assert.deepEqual(harness.state.tabs, ["monitor"]);
  assert.equal(harness.state.tab, "monitor");
  assert.equal(harness.state.roomFiles?.id, "room-1");
  assert.equal(harness.state.missing, 0);
  assert.equal(harness.state.errors.length, 0);
});

test("notification room query starts first, tab save completes first: one undo, late room result ignored", async () => {
  const rooms = deferred();
  const save = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    listRoomsImpl: () => rooms.promise,
    saveImpl: () => save.promise,
  });
  const filesRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  const tabRun = harness.navigator.requestTab("tasks");
  await settle();
  assert.equal(harness.state.saves, 1);
  save.resolve(saved(2));
  await tabRun;
  assert.equal(harness.state.tab, "tasks");
  assert.deepEqual(harness.state.tabs, ["tasks"]);
  assert.equal(harness.state.undo?.count, 2);
  assert.equal(harness.state.undoNotices, 1);
  assert.equal(harness.state.savedUndos.length, 1);
  assert.equal(harness.state.dirty, false);

  rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
  await filesRun;
  await settle();
  assert.equal(harness.state.tab, "tasks");
  assert.equal(harness.state.roomFiles, null);
  assert.equal(harness.state.roomFilesSets.length, 0);
  assert.equal(harness.state.undoNotices, 1, "late notification must not republish undo");
  assert.equal(harness.state.savedUndos.length, 1);
  assert.equal(harness.state.saves, 1);
});

test("F-06a pending save result expires without undo on missing room, query failure, cancel or settings subpage switch", async () => {
  // 1) Missing room after save already completed: stay on settings, drop pending undo, no stale undo later.
  {
    const save = deferred();
    const rooms = deferred();
    const harness = makeHarness({
      tab: "settings",
      dirty: true,
      rooms: [],
      removed: [],
      saveImpl: () => save.promise,
      listRoomsImpl: () => rooms.promise,
    });
    const tabRun = harness.navigator.requestTab("watch");
    await settle();
    const filesRun = harness.navigator.openTaskRoomFiles("room-1");
    await settle();
    save.resolve(saved(5));
    await tabRun;
    assert.equal(harness.state.dirty, false);
    rooms.resolve([]);
    await filesRun;
    await settle();
    assert.equal(harness.state.tab, "settings");
    assert.equal(harness.state.missing, 1);
    assert.equal(harness.state.undo, null);
    assert.equal(harness.state.undoNotices, 0);
    assert.equal(harness.state.savedUndos.length, 0);
    assert.equal(harness.state.roomFiles, null);
    // A later clean leave must not resurrect the expired pending undo.
    await harness.navigator.requestTab("tasks");
    assert.equal(harness.state.saves, 1);
    assert.equal(harness.state.tab, "tasks");
    assert.equal(harness.state.undoNotices, 0);
    assert.equal(harness.state.undo, null);
  }

  // 2) Room query rejects after save completed: report error once, stay on settings, expire undo.
  {
    const save = deferred();
    const rooms = deferred();
    const harness = makeHarness({
      tab: "settings",
      dirty: true,
      saveImpl: () => save.promise,
      listRoomsImpl: () => rooms.promise,
    });
    const tabRun = harness.navigator.requestTab("tasks");
    await settle();
    const filesRun = harness.navigator.openTaskRoomFiles("room-1");
    await settle();
    save.resolve(saved(4));
    await tabRun;
    const error = new Error("rooms unavailable");
    rooms.reject(error);
    await filesRun;
    await settle();
    assert.equal(harness.state.errors.length, 1);
    assert.equal(harness.state.errors[0], error);
    assert.equal(harness.state.tab, "settings");
    assert.deepEqual(harness.state.tabs, []);
    assert.equal(harness.state.undo, null);
    assert.equal(harness.state.undoNotices, 0);
    assert.equal(harness.state.savedUndos.length, 0);
    // Later leave is clean and does not replay the dropped undo.
    await harness.navigator.requestTab("watch");
    assert.equal(harness.state.tab, "watch");
    assert.equal(harness.state.undoNotices, 0);
    assert.equal(harness.state.saves, 1);
  }

  // 3) Same-tab settings cancel and settings subpage switch both drop the pending undo.
  for (const mode of ["same-tab", "subpage"]) {
    const save = deferred();
    const rooms = deferred();
    const harness = makeHarness({
      tab: "settings",
      dirty: true,
      saveImpl: () => save.promise,
      listRoomsImpl: () => rooms.promise,
    });
    const tabRun = harness.navigator.requestTab("watch");
    await settle();
    const filesRun = harness.navigator.openTaskRoomFiles("room-1");
    await settle();
    save.resolve(saved(6));
    await tabRun;
    if (mode === "same-tab") {
      await harness.navigator.requestTab("settings");
    } else {
      // FFmpeg/proxy alert opens another settings subpage: navSeq advances, tab stays settings.
      harness.state.seq.current += 1;
    }
    rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
    await filesRun;
    await settle();
    assert.equal(harness.state.tab, "settings", mode);
    assert.deepEqual(harness.state.tabs, [], mode);
    assert.equal(harness.state.roomFiles, null, mode);
    assert.equal(harness.state.undo, null, mode);
    assert.equal(harness.state.undoNotices, 0, mode);
    assert.equal(harness.state.savedUndos.length, 0, mode);
    // Later clean leave does not republish the expired pending undo.
    await harness.navigator.requestTab("tasks");
    assert.equal(harness.state.tab, "tasks", mode);
    assert.equal(harness.state.undo, null, mode);
    assert.equal(harness.state.undoNotices, 0, mode);
    assert.equal(harness.state.saves, 1, mode);
  }
});

test("F-06a new draft typed while slow room query still pending discards old pending undo and saves new draft", async () => {
  const save1 = deferred();
  const save2 = deferred();
  const rooms = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save1.promise,
    listRoomsImpl: () => rooms.promise,
  });
  const tabRun = harness.navigator.requestTab("monitor");
  await settle();
  const filesRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  save1.resolve(saved(1));
  await tabRun;
  assert.equal(harness.state.dirty, false);
  // User edits settings again while the notification room query is still in flight.
  harness.state.dirty = true;
  harness.state.saveImpl = () => save2.promise;

  rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
  await settle();
  assert.equal(harness.state.saves, 2, "new draft must trigger a fresh save, not reuse old undo");
  assert.equal(harness.state.tab, "settings");
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.undo, null);
  assert.equal(harness.state.undoNotices, 0);
  assert.equal(harness.state.savedUndos.length, 0);

  save2.resolve(saved(2));
  await filesRun;
  await settle();
  assert.equal(harness.state.saves, 2);
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo?.count, 2);
  assert.equal(harness.state.undoNotices, 1);
  assert.equal(harness.state.savedUndos.length, 1);
  assert.deepEqual(harness.state.tabs, ["monitor"]);
  assert.equal(harness.state.roomFiles?.id, "room-1");
});

test("F-06a pendingDraft from in-flight save during slow room query is preserved and triggers a fresh save", async () => {
  const save1 = deferred();
  const save2 = deferred();
  const rooms = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save1.promise,
    listRoomsImpl: () => rooms.promise,
  });
  const tabRun = harness.navigator.requestTab("monitor");
  await settle();
  const filesRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  save1.resolve(saved(1, true));
  await tabRun;
  await settle();
  assert.equal(harness.state.pendingDrafts.length, 1);
  assert.equal(harness.state.dirty, true);
  assert.equal(harness.state.tab, "settings");
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.undo, null);
  assert.equal(harness.state.undoNotices, 0);
  assert.equal(harness.state.savedUndos.length, 0);
  assert.equal(harness.state.cleanNotices, 0, "pending draft must not be marked clean or handed off");

  harness.state.saveImpl = () => save2.promise;
  rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
  await settle();
  assert.equal(harness.state.saves, 2, "pending draft must be saved again instead of reusing old result");
  assert.equal(harness.state.dirty, true);
  assert.equal(harness.state.tab, "settings");
  save2.resolve(saved(2));
  await filesRun;
  await settle();
  assert.equal(harness.state.dirty, false);
  assert.equal(harness.state.undo?.count, 2);
  assert.equal(harness.state.undoNotices, 1);
  assert.equal(harness.state.savedUndos.length, 1);
  assert.deepEqual(harness.state.tabs, ["monitor"]);
  assert.equal(harness.state.roomFiles?.id, "room-1");
});

test("F-06a new draft whose retry save fails stays in settings with draft preserved and no undo", async () => {
  const save1 = deferred();
  const rooms = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save1.promise,
    listRoomsImpl: () => rooms.promise,
  });
  const tabRun = harness.navigator.requestTab("monitor");
  await settle();
  const filesRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  save1.resolve(saved(1));
  await tabRun;
  harness.state.dirty = true;
  harness.state.saveImpl = async () => ({ ok: false, undo: null, hasPendingDraft: true });

  rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
  await filesRun;
  await settle();
  assert.equal(harness.state.saves, 2);
  assert.equal(harness.state.tab, "settings");
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.roomFiles, null);
  assert.equal(harness.state.dirty, true, "new draft must remain dirty after failed retry");
  assert.equal(harness.state.undo, null);
  assert.equal(harness.state.undoNotices, 0);
  assert.equal(harness.state.savedUndos.length, 0);
});

test("F-06b settleWithoutLeave checks mounted state inside the microtask and never publishes undo after unmount", async () => {
  const save = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
  });
  // Hook clean callback to unmount after the waiter schedules settleWithoutLeave but before its microtask runs.
  harness.state.cleanImpl = () => {
    harness.state.dirty = false;
    queueMicrotask(() => {
      harness.state.mounted = false;
    });
  };
  const run = harness.navigator.requestTab("watch");
  await settle();
  // Same-tab cancel makes the waiter stale and stay on settings, scheduling settleWithoutLeave.
  await harness.navigator.requestTab("settings");
  save.resolve(saved(7));
  await run;
  await settle();
  assert.equal(harness.state.tab, "settings");
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.cleanNotices, 1);
  assert.equal(harness.state.savedUndos.length, 0, "microtask must skip callback after unmount");
  assert.equal(harness.state.undoNotices, 0);
  assert.equal(harness.state.errors.length, 0);
});

test("pending leave undo drops keys overwritten by topbar preferences before publishing", async () => {
  const save = deferred();
  const rooms = deferred();
  const undo = {
    before: { theme: "light", proxyUrl: "http://127.0.0.1:7890" },
    count: 2,
    proxyRevision: 5,
  };
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
    listRoomsImpl: () => rooms.promise,
    filterUndo: (current, keys) => removeSettingsUndoKeys(current, keys),
  });
  const tabRun = harness.navigator.requestTab("watch");
  await settle();
  const filesRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  save.resolve({ ok: true, undo, hasPendingDraft: false });
  await tabRun;
  // Topbar writes theme while pending undo is waiting for the slow room query.
  harness.navigator.discardUndoKeys(["theme"]);
  rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
  await filesRun;
  await settle();
  assert.equal(harness.state.undoNotices, 1);
  assert.deepEqual(harness.state.undo, {
    before: { proxyUrl: "http://127.0.0.1:7890" },
    count: 1,
    proxyRevision: 5,
  });
  assert.deepEqual(harness.state.savedUndos, [
    {
      before: { proxyUrl: "http://127.0.0.1:7890" },
      count: 1,
      proxyRevision: 5,
    },
  ]);
});

test("cancelPendingLeave expires a held undo while a slow notification query is in flight", async () => {
  const save = deferred();
  const rooms = deferred();
  const harness = makeHarness({
    tab: "settings",
    dirty: true,
    saveImpl: () => save.promise,
    listRoomsImpl: () => rooms.promise,
  });
  const tabRun = harness.navigator.requestTab("watch");
  await settle();
  const filesRun = harness.navigator.openTaskRoomFiles("room-1");
  await settle();
  save.resolve(saved(3));
  await tabRun;
  harness.navigator.cancelPendingLeave();
  rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
  await filesRun;
  await settle();
  assert.equal(harness.state.tab, "settings");
  assert.deepEqual(harness.state.tabs, []);
  assert.equal(harness.state.roomFiles, null);
  assert.equal(harness.state.undo, null);
  assert.equal(harness.state.undoNotices, 0);
  assert.equal(harness.state.savedUndos.length, 0);
});

function makeSettingsNavigationHarness(initial) {
  const state = {
    tab: "settings",
    roomFiles: null,
    mounted: true,
    seq: { current: 0 },
    undo: null,
    undoNotices: 0,
    savedUndos: [],
    pendingDrafts: [],
    tabs: [],
    roomFilesSets: [],
    missing: 0,
    errors: [],
    cleanNotices: 0,
    rooms: [{ room: { id: "room-1", title: "Room One" } }],
    removed: [],
    listRoomsImpl: null,
    listRemovedImpl: null,
  };
  state.listRoomsImpl = async () => state.rooms;
  state.listRemovedImpl = async () => state.removed;
  let form = { ...initial };
  let baselineJson = JSON.stringify(initial);
  let saveSeqCounter = 0;
  const updateCalls = [];
  const updateQueue = [];
  const journal = createSettingsEditJournal();
  const savingRef = { current: null };
  const confirmation = createSettingsConfirmationTracker();
  confirmation.applyRead(initial, confirmation.beginRead());
  const flowErrors = [];
  const savedConfirmed = [];
  let saveCommittedCount = 0;
  let navigator;
  const flow = createSettingsSaveFlow({
    nextSaveSeq: () => {
      saveSeqCounter += 1;
      return saveSeqCounter;
    },
    isLatestSave: (seq) => seq === saveSeqCounter,
    isMounted: () => state.mounted,
    getLoadFailed: () => false,
    getProxyConflict: () => false,
    getForm: () => form,
    getBaselineJson: () => baselineJson,
    getProxyRevision: () => 3,
    applyForm: (next) => {
      form = next;
    },
    applyBaseline: (json) => {
      baselineJson = json;
    },
    setSaving: () => {},
    rememberProxyRevision: () => {},
    setProxyConflict: () => {},
    openProxyPage: () => {},
    notifyError: (error) => flowErrors.push(error),
    notifySuccess: () => {},
    translate: (key) => key,
    settingsUpdate: (...args) => {
      updateCalls.push(args);
      return updateQueue.shift().promise;
    },
    proxyRuntime: async () => ({}),
    checkProxyUrl: () => null,
    onSaveCommitted: () => {
      saveCommittedCount += 1;
      navigator.invalidatePendingUndo();
    },
    onSaved: (settings) => {
      savedConfirmed.push(settings);
      return settings.language;
    },
    onAfterSavedRefresh: () => {},
    resolveSavedLanguage: (settings) => settings.language,
    confirmation,
    journal,
    savingRef,
  });
  const dirty = () =>
    hasPendingSettingsDraft({
      loadFailed: false,
      form,
      baseline: parseSettingsBaseline(baselineJson),
    });
  navigator = createTabNavigator({
    navSeq: state.seq,
    isMounted: () => state.mounted,
    getTab: () => state.tab,
    getRoomFiles: () => state.roomFiles,
    getSettingsDirty: dirty,
    saveSettings: () => flow.save({ quiet: true }),
    onSettingsSaved: (undo, pendingDraft) => {
      if (pendingDraft) {
        state.pendingDrafts.push({ undo, pendingDraft });
        return;
      }
      state.savedUndos.push(undo);
      if (undo && undo.count > 0) {
        state.undo = undo;
        state.undoNotices += 1;
      }
    },
    onSettingsClean: () => {
      state.cleanNotices += 1;
    },
    filterUndo: (undo, keys) => removeSettingsUndoKeys(undo, keys),
    clearSettingsUndo: () => {
      state.undo = null;
    },
    setTab: (tab) => {
      state.tabs.push(tab);
      state.tab = tab;
    },
    setRoomFiles: (room) => {
      state.roomFilesSets.push(room);
      state.roomFiles = room;
    },
    preloadFilesPage: () => {},
    listRooms: () => state.listRoomsImpl(),
    listRemovedRooms: () => state.listRemovedImpl(),
    onMissingRoomFiles: () => {
      state.missing += 1;
    },
    onError: (error) => state.errors.push(error),
  });
  return {
    state,
    flow,
    navigator,
    updateQueue,
    updateCalls,
    confirmation,
    flowErrors,
    savedConfirmed,
    getForm: () => form,
    getBaseline: () => parseSettingsBaseline(baselineJson),
    getSaveCommittedCount: () => saveCommittedCount,
  };
}

const navigationBase = {
  theme: "light",
  language: "zh-CN",
  monitorIntervalSec: 30,
  notifyEnabled: true,
  proxyEnabled: false,
  proxyUrl: "",
  proxyPlatforms: ["bilibili"],
  closeAction: "tray",
  preventSleep: false,
};

test("R-04 慢查房暂存撤销被后续手动保存覆盖：禁止发布过期撤销且导航仍完成", async () => {
  const initial = { ...navigationBase };
  const h = makeSettingsNavigationHarness(initial);
  const rooms = deferred();
  h.state.listRoomsImpl = () => rooms.promise;
  h.flow.patchForm({ monitorIntervalSec: 60 });
  const update1 = deferred();
  h.updateQueue.push(update1);
  const tabRun = h.navigator.requestTab("monitor");
  await settle();
  const filesRun = h.navigator.openTaskRoomFiles("room-1");
  await settle();
  assert.equal(h.updateCalls.length, 1);
  update1.resolve({ settings: { ...initial, monitorIntervalSec: 60 }, proxyRevision: 3 });
  await tabRun;
  await settle();
  // 保存 1 完成并暂存撤销（30 -> 60），导航仍在等慢查房。
  assert.equal(h.state.tab, "settings");
  assert.deepEqual(h.state.tabs, []);
  assert.equal(h.state.undo, null);
  assert.equal(h.state.undoNotices, 0);
  assert.equal(h.state.savedUndos.length, 0);

  // 用户留在设置页改成 90 并手动保存成功：旧暂存撤销必须作废。
  h.flow.patchForm({ monitorIntervalSec: 90 });
  const update2 = deferred();
  h.updateQueue.push(update2);
  const manualRun = h.flow.save();
  assert.equal(h.updateCalls.length, 2);
  update2.resolve({ settings: { ...initial, monitorIntervalSec: 90 }, proxyRevision: 3 });
  const manualResult = await manualRun;
  assert.equal(manualResult.ok, true);
  assert.equal(manualResult.hasPendingDraft, false);
  assert.equal(h.getForm().monitorIntervalSec, 90);
  assert.equal(h.getBaseline().monitorIntervalSec, 90);

  rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
  await filesRun;
  await settle();
  assert.equal(h.state.tab, "monitor");
  assert.deepEqual(h.state.tabs, ["monitor"]);
  assert.equal(h.state.roomFiles?.id, "room-1");
  assert.equal(h.state.undo, null, "stale leave undo must not be published");
  assert.equal(h.state.undoNotices, 0);
  assert.equal(h.state.savedUndos.length, 0);
  assert.equal(h.updateCalls.length, 2);
  assert.equal(h.getForm().monitorIntervalSec, 90);
});

test("R-04 多字段暂存撤销被后续手动保存覆盖时整体作废，不覆盖已确认保存", async () => {
  const initial = { ...navigationBase };
  const h = makeSettingsNavigationHarness(initial);
  const rooms = deferred();
  h.state.listRoomsImpl = () => rooms.promise;
  h.flow.patchForm({ monitorIntervalSec: 60, notifyEnabled: false });
  const update1 = deferred();
  h.updateQueue.push(update1);
  const tabRun = h.navigator.requestTab("monitor");
  await settle();
  const filesRun = h.navigator.openTaskRoomFiles("room-1");
  await settle();
  update1.resolve({
    settings: { ...initial, monitorIntervalSec: 60, notifyEnabled: false },
    proxyRevision: 3,
  });
  await tabRun;
  await settle();
  assert.equal(h.state.undo, null);
  // 手动保存只改 monitor 90，仍使包含 notify 的旧离页撤销整体过期。
  h.flow.patchForm({ monitorIntervalSec: 90 });
  const update2 = deferred();
  h.updateQueue.push(update2);
  const manualRun = h.flow.save();
  update2.resolve({
    settings: { ...initial, monitorIntervalSec: 90, notifyEnabled: false },
    proxyRevision: 3,
  });
  await manualRun;
  rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
  await filesRun;
  await settle();
  assert.equal(h.state.tab, "monitor");
  assert.equal(h.state.undo, null);
  assert.equal(h.state.undoNotices, 0);
  assert.equal(h.state.savedUndos.length, 0);
  assert.equal(h.getForm().monitorIntervalSec, 90);
  assert.equal(h.getForm().notifyEnabled, false);
});

test("R-04 二次保存待完成时共享等待并发布新撤销；失败时保留草稿且旧撤销可在放弃草稿后使用", async () => {
  // A) 手动保存 2 在途时查房返回：等待保存 2，成功后发布保存 2 的撤销（前值 60）。
  {
    const initial = { ...navigationBase };
    const h = makeSettingsNavigationHarness(initial);
    const rooms = deferred();
    h.state.listRoomsImpl = () => rooms.promise;
    h.flow.patchForm({ monitorIntervalSec: 60 });
    const update1 = deferred();
    h.updateQueue.push(update1);
    const tabRun = h.navigator.requestTab("monitor");
    await settle();
    const filesRun = h.navigator.openTaskRoomFiles("room-1");
    await settle();
    update1.resolve({ settings: { ...initial, monitorIntervalSec: 60 }, proxyRevision: 3 });
    await tabRun;
    await settle();
    h.flow.patchForm({ monitorIntervalSec: 90 });
    const update2 = deferred();
    h.updateQueue.push(update2);
    const manualRun = h.flow.save();
    rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
    await settle();
    assert.equal(h.state.tab, "settings");
    assert.deepEqual(h.state.tabs, []);
    assert.equal(h.state.undo, null);
    assert.equal(h.state.undoNotices, 0);
    update2.resolve({ settings: { ...initial, monitorIntervalSec: 90 }, proxyRevision: 3 });
    await manualRun;
    await filesRun;
    await settle();
    assert.equal(h.state.tab, "monitor");
    assert.deepEqual(h.state.tabs, ["monitor"]);
    assert.equal(h.state.undo?.before.monitorIntervalSec, 60);
    assert.equal(h.state.undo?.count, 1);
    assert.equal(h.state.undoNotices, 1);
    assert.equal(h.state.savedUndos.length, 1);
    assert.equal(h.updateCalls.length, 2);
  }

  // B) 手动保存 2 失败时查房返回：留在设置页保留草稿；放弃草稿后旧撤销仍可用。
  {
    const initial = { ...navigationBase };
    const h = makeSettingsNavigationHarness(initial);
    const rooms = deferred();
    h.state.listRoomsImpl = () => rooms.promise;
    h.flow.patchForm({ monitorIntervalSec: 60 });
    const update1 = deferred();
    h.updateQueue.push(update1);
    const tabRun = h.navigator.requestTab("monitor");
    await settle();
    const filesRun = h.navigator.openTaskRoomFiles("room-1");
    await settle();
    update1.resolve({ settings: { ...initial, monitorIntervalSec: 60 }, proxyRevision: 3 });
    await tabRun;
    await settle();
    h.flow.patchForm({ monitorIntervalSec: 90 });
    const update2 = deferred();
    h.updateQueue.push(update2);
    const manualRun = h.flow.save();
    rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
    await settle();
    const failure = new Error("manual save failed");
    update2.reject(failure);
    await manualRun;
    await filesRun;
    await settle();
    assert.equal(h.state.tab, "settings");
    assert.deepEqual(h.state.tabs, []);
    assert.equal(h.state.roomFiles, null);
    assert.equal(h.getForm().monitorIntervalSec, 90);
    assert.equal(h.getBaseline().monitorIntervalSec, 60);
    assert.deepEqual(h.flowErrors, [failure]);
    assert.equal(h.state.undo, null);
    assert.equal(h.state.undoNotices, 0);
    assert.equal(h.state.savedUndos.length, 0);

    // 用户放弃草稿后无新写入离页：保存 1 的旧撤销仍有效。
    h.flow.discardFormDrafts();
    await h.navigator.requestTab("tasks");
    await settle();
    assert.equal(h.state.tab, "tasks");
    assert.equal(h.state.undo?.before.monitorIntervalSec, 30);
    assert.equal(h.state.undo?.count, 1);
    assert.equal(h.state.undoNotices, 1);
    assert.equal(h.state.savedUndos.length, 1);
    assert.equal(h.updateCalls.length, 2);
  }
});

test("R-04 取消查房、无新写入与二次保存带新草稿的撤销规则", async () => {
  // A) 手动保存成功后取消查房：留在设置页且无过期撤销，后续干净离页也不弹旧撤销。
  {
    const initial = { ...navigationBase };
    const h = makeSettingsNavigationHarness(initial);
    const rooms = deferred();
    h.state.listRoomsImpl = () => rooms.promise;
    h.flow.patchForm({ monitorIntervalSec: 60 });
    const update1 = deferred();
    h.updateQueue.push(update1);
    const tabRun = h.navigator.requestTab("monitor");
    await settle();
    const filesRun = h.navigator.openTaskRoomFiles("room-1");
    await settle();
    update1.resolve({ settings: { ...initial, monitorIntervalSec: 60 }, proxyRevision: 3 });
    await tabRun;
    await settle();
    h.flow.patchForm({ monitorIntervalSec: 90 });
    const update2 = deferred();
    h.updateQueue.push(update2);
    const manualRun = h.flow.save();
    update2.resolve({ settings: { ...initial, monitorIntervalSec: 90 }, proxyRevision: 3 });
    await manualRun;
    h.navigator.cancelPendingLeave();
    rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
    await filesRun;
    await settle();
    assert.equal(h.state.tab, "settings");
    assert.deepEqual(h.state.tabs, []);
    assert.equal(h.state.roomFiles, null);
    assert.equal(h.state.undo, null);
    assert.equal(h.state.undoNotices, 0);
    await h.navigator.requestTab("tasks");
    await settle();
    assert.equal(h.state.tab, "tasks");
    assert.equal(h.state.undo, null);
    assert.equal(h.state.undoNotices, 0);
    assert.equal(h.updateCalls.length, 2);
  }

  // B) 无新写入：查房返回正常离页并发布保存 1 的撤销。
  {
    const initial = { ...navigationBase };
    const h = makeSettingsNavigationHarness(initial);
    const rooms = deferred();
    h.state.listRoomsImpl = () => rooms.promise;
    h.flow.patchForm({ monitorIntervalSec: 60 });
    const update1 = deferred();
    h.updateQueue.push(update1);
    const tabRun = h.navigator.requestTab("monitor");
    await settle();
    const filesRun = h.navigator.openTaskRoomFiles("room-1");
    await settle();
    update1.resolve({ settings: { ...initial, monitorIntervalSec: 60 }, proxyRevision: 3 });
    await tabRun;
    await settle();
    rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
    await filesRun;
    await settle();
    assert.equal(h.state.tab, "monitor");
    assert.equal(h.state.undo?.before.monitorIntervalSec, 30);
    assert.equal(h.state.undo?.count, 1);
    assert.equal(h.state.undoNotices, 1);
    assert.equal(h.state.savedUndos.length, 1);
    assert.equal(h.updateCalls.length, 1);
  }

  // C) 手动保存 2 期间又改新草稿（pendingDraft）：旧撤销作废，查房返回后保存新草稿并发布新撤销。
  {
    const initial = { ...navigationBase };
    const h = makeSettingsNavigationHarness(initial);
    const rooms = deferred();
    h.state.listRoomsImpl = () => rooms.promise;
    h.flow.patchForm({ monitorIntervalSec: 60 });
    const update1 = deferred();
    h.updateQueue.push(update1);
    const tabRun = h.navigator.requestTab("monitor");
    await settle();
    const filesRun = h.navigator.openTaskRoomFiles("room-1");
    await settle();
    update1.resolve({ settings: { ...initial, monitorIntervalSec: 60 }, proxyRevision: 3 });
    await tabRun;
    await settle();
    h.flow.patchForm({ monitorIntervalSec: 90 });
    const update2 = deferred();
    h.updateQueue.push(update2);
    const manualRun = h.flow.save();
    h.flow.patchForm({ notifyEnabled: false });
    update2.resolve({ settings: { ...initial, monitorIntervalSec: 90 }, proxyRevision: 3 });
    const manualResult = await manualRun;
    assert.equal(manualResult.ok, true);
    assert.equal(manualResult.hasPendingDraft, true);
    assert.equal(h.getForm().notifyEnabled, false);
    assert.equal(h.getBaseline().notifyEnabled, true);
    const update3 = deferred();
    h.updateQueue.push(update3);
    rooms.resolve([{ room: { id: "room-1", title: "Room One" } }]);
    await settle();
    assert.equal(h.updateCalls.length, 3);
    assert.equal(h.state.tab, "settings");
    update3.resolve({
      settings: { ...initial, monitorIntervalSec: 90, notifyEnabled: false },
      proxyRevision: 3,
    });
    await filesRun;
    await settle();
    assert.equal(h.state.tab, "monitor");
    // 保存 2 已确认 monitor 90；保存 3 只撤销新草稿 notifyEnabled（前值 true），旧撤销 30 已作废。
    assert.deepEqual(h.state.undo?.before, { notifyEnabled: true });
    assert.equal(h.state.undo?.count, 1);
    assert.equal(h.state.undoNotices, 1);
    assert.equal(h.state.savedUndos.length, 1);
  }
});

test("settings save contract preserves drafts created during save and removes write-only saving state", () => {
  const app = readFileSync(new URL("../src/App.tsx", import.meta.url), "utf8");
  const view = readFileSync(
    new URL("../src/features/settings/SettingsView.tsx", import.meta.url),
    "utf8",
  );
  const flow = readFileSync(
    new URL("../src/features/settings/settingsSaveFlow.ts", import.meta.url),
    "utf8",
  );
  const leaveGuard = readFileSync(
    new URL("../src/lib/settingsLeaveGuard.ts", import.meta.url),
    "utf8",
  );
  assert.match(leaveGuard, /export type SettingsLeaveSaveResult<Undo> = \{[\s\S]*?ok: boolean;[\s\S]*?undo: Undo \| null;[\s\S]*?hasPendingDraft\?: boolean;/);
  assert.match(view, /export type SettingsSaveResult = SettingsLeaveSaveResult<SettingsUndo>;/);

  // SettingsView 接入生产保存流程，按实际未保存差异判定草稿，不再使用编辑次数/修订号推断。
  assert.doesNotMatch(view, /draftRevisionRef/);
  assert.match(view, /createSettingsSaveFlow\(/);
  assert.match(flow, /planSettingsSave\(/);
  assert.match(flow, /applySettingsSaveResult\(/);
  assert.match(flow, /hasPendingDraft: hasPendingSettingsDraft\(/);
  assert.match(flow, /if \(plan\.kind === "clean"\) \{[\s\S]{0,180}return Promise\.resolve\(\{ ok: true, undo: null, hasPendingDraft: false \}\);/);
  assert.match(flow, /if \(plan\.kind === "failed"\) return Promise\.resolve\(failedSave\(\)\);/);
  // 初始加载失败且无表单/草稿不能伪装为待保存草稿挡住离页；save 仍会失败拒绝写入未加载表单。
  assert.match(view, /onDirtyChange\?\.\(dirty, changedCount\)/);
  assert.doesNotMatch(view, /dirty \|\| loadFailed/);
  assert.match(flow, /const formSnapshot = deps\.getForm\(\);/);
  assert.match(flow, /const running = deps\.savingRef\.current;\s*if \(running\) return running;/);
  assert.match(view, /onRegisterSave\?: \(save: \(\(options\?: \{ quiet\?: boolean \}\) => Promise<SettingsSaveResult>\) \| null\) => void;/);
  const immediateStart = view.indexOf("const saveImmediate = useCallback");
  const immediateEnd = view.indexOf("const syncExternal = useCallback", immediateStart);
  assert.ok(immediateStart > 0 && immediateEnd > immediateStart);
  assert.doesNotMatch(
    view.slice(immediateStart, immediateEnd),
    /draftRevisionRef/,
    "immediate settings are persisted independently and must not block leave as draft edits",
  );
  // 代理冲突/校验失败/异常返回 ok:false 并保留草稿；普通错误由保存实现单次提示，异常由 guard 单次上报。
  const beforeCommit = flow.slice(flow.indexOf("const save = (options?:"), flow.indexOf("const seq = deps.nextSaveSeq()"));
  assert.match(beforeCommit, /if \(proxyConflictAtStart \|\| proxyRevisionAtStart === null\) \{[\s\S]{0,360}return Promise\.resolve\(failedSave\(\)\);/);
  assert.match(beforeCommit, /if \(urlCheck\?\.blocking\) \{[\s\S]{0,360}return Promise\.resolve\(failedSave\(\)\);/);
  assert.match(flow, /catch \(err\) \{\s*if \(deps\.isMounted\(\) && deps\.isLatestSave\(seq\)\) \{/);
  assert.match(flow, /return failedSave\(\);\s*\} finally \{\s*if \(deps\.isMounted\(\)\) deps\.setSaving\(false\);/);
  assert.match(flow, /if \(!deps\.isMounted\(\) \|\| !deps\.isLatestSave\(seq\)\) \{\s*return failedSave\(\);\s*\}/);
  // 顶栏外部同步只合并表单/基线并记入日志，不允许推进 saveSeq 作废在途保存结果。
  const syncStart = view.indexOf("const syncExternal = useCallback");
  const syncEnd = view.indexOf("// 运行快照的配置版本变了", syncStart);
  assert.ok(syncStart > 0 && syncEnd > syncStart);
  const syncBody = view.slice(syncStart, syncEnd);
  assert.match(syncBody, /saveFlow\.syncExternal\(next\);/);
  assert.doesNotMatch(syncBody, /invalidateRequestSeq|nextRequestSeq/);
  assert.match(view, /const load = useCallback[\s\S]*?invalidateRequestSeq\(saveSeq\);/);
  assert.match(view, /mountedRef\.current = false;\s*invalidateRequestSeq\(saveSeq\);/);
  const saveStart = flow.indexOf("const save = (options?:");
  const saveEnd = flow.indexOf("\n  return {\n    save,", saveStart);
  const saveBody = flow.slice(saveStart, saveEnd);
  assert.ok(saveStart > 0 && saveEnd > saveStart && saveBody.length > 0);
  const firstRecheckPos = saveBody.indexOf("if (!deps.isMounted() || !deps.isLatestSave(seq))");
  const applyPos = saveBody.indexOf("applySettingsSaveResult({");
  const rememberPos = saveBody.indexOf("deps.rememberProxyRevision(savedProxyRevision)");
  const waitPos = saveBody.indexOf("await deps.proxyRuntime();");
  const confirmedPos = saveBody.indexOf("const confirmedSettings = deps.confirmation.mergeWriteSnapshot(");
  const syncAppPos = saveBody.indexOf("deps.onSaved(confirmedSettings, writeOrder)");
  const pendingPos = saveBody.indexOf("hasPendingDraft: hasPendingSettingsDraft({");
  assert.ok(
    firstRecheckPos > 0 &&
      firstRecheckPos < confirmedPos &&
      confirmedPos < applyPos &&
      applyPos < rememberPos &&
      rememberPos < syncAppPos &&
      syncAppPos < waitPos &&
      waitPos < pendingPos,
    "save must reject stale responses, bind revision and sync App before proxy wait, then recheck draft changes",
  );
  assert.doesNotMatch(
    saveBody.slice(waitPos),
    /invalidateRequestSeq|syncExternal/,
    "external sync during proxyRuntime wait must not invalidate the save or be reported as a pending draft",
  );
  const undoChangesPos = view.indexOf("const undoChanges = useCallback");
  const undoChangesEnd = view.indexOf("const saveItems = useMemo", undoChangesPos);
  assert.ok(undoChangesPos > 0 && undoChangesEnd > undoChangesPos);
  assert.doesNotMatch(view.slice(undoChangesPos, undoChangesEnd), /draftRevisionRef/);

  // App 不再保留只写不读的 settingsSaving / settingsDirty 状态和 ref；保存回调仅在无新草稿时清脏并保留撤销。
  assert.doesNotMatch(app, /settingsSavingRef|settingsSaving\b|setSettingsSaving|setSettingsDirty|settingsChangedCount/);
  assert.match(app, /const settingsDirtyRef = useRef\(false\);/);
  assert.match(
    app,
    /saveSettings: \(\) => settingsSaveRef\.current\?\.\(\{ quiet: true \}\) \?\? null,/,
  );
  assert.match(
    app,
    /onSettingsSaved: \(undo, pendingDraft\) => \{\s*if \(pendingDraft\) \{[\s\S]{0,180}settingsDirtyRef\.current = true;\s*return;\s*\}[\s\S]{0,120}settingsDirtyRef\.current = false;/,
  );
  assert.match(app, /if \(undo && undo\.count > 0\) setSettingsUndo\(undo\);/);
  const settingsViewRender = app.slice(app.indexOf("<SettingsView"), app.indexOf("/>", app.indexOf("<SettingsView")) + 2);
  assert.doesNotMatch(settingsViewRender, /setSettingsDirty|settingsSaving/);
});
