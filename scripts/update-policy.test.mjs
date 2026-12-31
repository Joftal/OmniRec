import { strict as assert } from "node:assert";
import { execFileSync } from "node:child_process";
import { generateKeyPairSync, sign, verify } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { createServer } from "vite";

async function reminderStore(t, storage = new Map()) {
  globalThis.localStorage = { getItem: k => storage.get(k) ?? null, setItem: (k,v) => storage.set(k,v) };
  const server = await createServer({
    configFile: false, appType: "custom",
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
    plugins: [{name:"fake-update-ipc",load(id) {
      if(id.endsWith("/lib/ipc.ts")) return `
        export const isTauri=()=>true;
        export const appCachedUpdate=async()=>({source:"cache",latestVersion:"0.2.0",hasUpdate:true,installerAsset:{name:"saved"}});
        export const appCheckUpdate=async()=>({source:"github",latestVersion:"0.3.0",hasUpdate:true});
      `;
    }}],
  });
  t.after(async()=>{delete globalThis.localStorage;await server.close();});
  return server.ssrLoadModule("/src/features/settings/updateStore.ts");
}

test("each launch checks once even after a recent check or retry", async t => {
  const now = Date.now();
  const storage = new Map([["omnirec.update.checked", String(now - 60_000)]]);
  const first = await reminderStore(t, storage);
  assert.ok(await first.checkUpdates(false));
  assert.equal(await first.checkUpdates(false), undefined);
  const second = await reminderStore(t, storage);
  assert.ok(await second.checkUpdates(false));
  storage.delete("omnirec.update.checked");
  storage.set("omnirec.update.retry", String(now + 15 * 60_000));
  const retrying = await reminderStore(t, storage);
  assert.ok(await retrying.checkUpdates(false));
});

test("startup timer checks after 9 seconds and every 24 hours until stopped", async t => {
  const {startUpdateChecks, useUpdates} = await reminderStore(t);
  const day = 24 * 60 * 60_000;
  t.mock.timers.enable({apis: ["Date", "setTimeout", "setInterval"], now: Date.now()});
  const checks = [];
  const stop = startUpdateChecks(version => checks.push(version));
  const tick = async ms => {
    t.mock.timers.tick(ms);
    await new Promise(resolve => setImmediate(resolve));
  };
  await tick(8_999);
  assert.equal(useUpdates.getState().result, null);
  await tick(1);
  assert.deepEqual(checks, ["0.3.0"]);
  for (let cycle = 1; cycle <= 3; cycle++) {
    await tick(day - 1);
    assert.equal(checks.length, cycle);
    await tick(1);
    assert.equal(checks.length, cycle + 1);
  }
  stop();
  await tick(day);
  assert.equal(checks.length, 4);
});

test("startup checks as soon as the resumed download finishes", async t => {
  const {startUpdateChecks, useUpdates, preference} = await reminderStore(t);
  t.mock.timers.enable({apis: ["setTimeout", "setInterval"]});
  preference("resume", "0.2.0");
  const checks = [];
  const stop = startUpdateChecks(version => checks.push(version));
  t.mock.timers.tick(9_000);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(useUpdates.getState().result.source, "cache");
  useUpdates.setState({busy: true});
  t.mock.timers.tick(60_000);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(checks, []);
  useUpdates.setState({busy: false});
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(checks, ["0.3.0"]);
  stop();
});

test("with automatic checks disabled startup restores only local progress", async t => {
  const {startUpdateChecks, useUpdates, preference} = await reminderStore(t,
    new Map([["omnirec.update.automatic", "off"]]));
  t.mock.timers.enable({apis: ["setTimeout", "setInterval"]});
  preference("resume", "0.2.0");
  const stop = startUpdateChecks(() => assert.fail("unexpected update notification"));
  t.mock.timers.tick(9_000);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(useUpdates.getState().result.source, "cache");
  stop();
});

test("a paused download does not delay the startup check", async t => {
  const {startUpdateChecks, useUpdates, preference} = await reminderStore(t);
  t.mock.timers.enable({apis: ["setTimeout", "setInterval"]});
  preference("resume", "pause:0.2.0");
  const stop = startUpdateChecks(() => {});
  t.mock.timers.tick(9_000);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(useUpdates.getState().result.source, "github");
  assert.equal(preference("resume"), "pause:0.2.0");
  stop();
});

test("automatic checks honor opt-out and deferral does not falsify version information", async t => {
  const storage = new Map([["omnirec.update.automatic", "off"]]);
  const {useUpdates,checkUpdates,deferUpdate,preference} = await reminderStore(t, storage);
  preference("resume","pause:0.3.0");
  await checkUpdates(false);
  assert.equal(useUpdates.getState().result,null);
  assert.equal((await checkUpdates(true)).hasUpdate,true);
  preference("automatic", "on");
  for(const skip of [false,true]) {
    deferUpdate("0.3.0",skip);
    const restarted = await reminderStore(t, storage);
    assert.equal(await restarted.checkUpdates(false),undefined);
    assert.equal(restarted.useUpdates.getState().result.hasUpdate,true);
    assert.equal((await restarted.checkUpdates(true)).latestVersion,"0.3.0");
  }
});

test("the last choice wins when switching between skip and remind later", async t => {
  const {deferUpdate, preference, checkUpdates} = await reminderStore(t);
  deferUpdate("0.3.0", true);
  deferUpdate("0.3.0", false);
  assert.equal(preference("skip"), "");
  assert.ok(Number(preference("later")) > Date.now());
  deferUpdate("0.3.0", true);
  assert.equal(preference("skip"), "0.3.0");
  assert.equal(preference("later"), "");
  assert.equal(await checkUpdates(false), undefined);
  assert.equal((await checkUpdates(true)).latestVersion, "0.3.0");
});

test("a daily check just before the reminder deadline does not postpone it another day", async t => {
  const {deferUpdate, preference, checkUpdates, useUpdates} = await reminderStore(t);
  const minute = 60_000;
  const day = 1440 * minute;
  let now = Date.now();
  t.mock.method(Date, "now", () => now);
  await checkUpdates(true);
  now += 10 * minute;
  deferUpdate("0.3.0", false);
  const due = now + day;
  assert.equal(Number(preference("later")), due);
  now = due - 10 * minute;
  const previous = useUpdates.getState().result;
  assert.equal(await checkUpdates(false), undefined);
  assert.notEqual(useUpdates.getState().result, previous);
  now = due - 1;
  assert.equal((await checkUpdates(true)).latestVersion, "0.3.0");
  now = due;
  useUpdates.setState({automatic: false});
  assert.equal(await checkUpdates(false), undefined);
  useUpdates.setState({automatic: true});
  assert.equal((await checkUpdates(false))?.latestVersion, "0.3.0");
  assert.equal(preference("later"), "");
  assert.equal(await checkUpdates(false), undefined);
});

test("renewal authenticates the original release and preserves immutable asset identities",t=>{
  const root=mkdtempSync(join(tmpdir(),"omnirec-renew-"));
  t.after(()=>rmSync(root,{recursive:true,force:true}));
  const {privateKey,publicKey}=generateKeyPairSync("ed25519");
  const env={...process.env,VERSION:"1.0.0",OMNIREC_UPDATE_PRIVATE_KEY:privateKey.export({format:"pem",type:"pkcs8"}),
    OMNIREC_UPDATE_PUBLIC_KEY:Buffer.from(publicKey.export({format:"jwk"}).x,"base64url").toString("base64")};
  const original=join(root,"original.json"),next=join(root,"next.json");
  const manifest={version:"1.0.0",protocol:1,channel:"stable",issued:1,expires:2,assets:[{name:"fixture",sha256:"fixture"}]};
  const payload=JSON.stringify(manifest);
  const signature=sign(null,Buffer.from(payload),privateKey).toString("base64");
  const renew=()=>execFileSync(process.execPath,["scripts/ci/renew-update.mjs",original,next],{env,stdio:"pipe"});
  writeFileSync(original,JSON.stringify({payload:payload.replace("fixture","changed"),signature}));
  assert.throws(renew);
  writeFileSync(original,JSON.stringify({payload,signature}));
  renew();
  const result=JSON.parse(readFileSync(next));
  assert.ok(verify(null,Buffer.from(result.payload),publicKey,Buffer.from(result.signature,"base64")));
  const m=JSON.parse(result.payload);
  assert.deepEqual(m.assets,manifest.assets);
  assert.equal(m.expires-m.issued,90*86400);
});

test("pending installers allow checks, failed checks retry early and manual checks bypass the timer", async t => {
  const storage = new Map();
  const realNow = Date.now;
  let now = realNow();
  let calls = 0;
  let response;
  const minute = 60000;
  globalThis.localStorage = {getItem: key => storage.get(key) ?? null, setItem: (key, value) => storage.set(key, value)};
  globalThis.testUpdateRequest = () => {
    calls++;
    if (response instanceof Error) throw response;
    return response;
  };
  const server = await createServer({
    configFile: false, appType: "custom",
    server: {middlewareMode: true, hmr: false, ws: false, watch: null},
    optimizeDeps: {noDiscovery: true},
    plugins: [{name: "stub-updater", load(id) {
      if (id.endsWith("/lib/ipc.ts")) return "export const isTauri=()=>true; export const appCachedUpdate=async()=>null; export const appCheckUpdate=async()=>globalThis.testUpdateRequest()";
    }}],
  });
  t.after(async () => {
    Date.now = realNow;
    delete globalThis.testUpdateRequest;
    delete globalThis.localStorage;
    await server.close();
  });
  const {checkUpdates, preference, useUpdates, updateBusy} = await server.ssrLoadModule("/src/features/settings/updateStore.ts");
  Date.now = () => now;
  preference("resume", "0.2.1");
  useUpdates.setState({status:"Update ready",busy:updateBusy(false,false,false)});
  const latest = {source:"github",latestVersion:"0.2.2",hasUpdate:true,installerAsset:{name:"new"}};
  response = latest;
  assert.equal(await checkUpdates(false), latest);
  assert.equal(preference("resume"), "0.2.1");
  await checkUpdates(false);
  assert.equal(calls, 1);
  for (const [failure, delay] of [
    [{source:"offline"},15],
    [{...latest,source:"jsdelivr",installerAsset:null,error:"missing"},30],
    [{...latest,source:"cache"},30],
    [new Error("IPC"),15],
  ]) {
    response = failure;
    if (failure instanceof Error) await assert.rejects(checkUpdates(true),/IPC/);
    else await checkUpdates(true);
    const before = calls;
    now += delay * minute - 1;
    await checkUpdates(false);
    assert.equal(calls,before);
    response = latest;
    now += 1;
    assert.equal(await checkUpdates(false), latest);
    assert.equal(calls,before+1);
    await checkUpdates(false);
    assert.equal(calls,before+1);
  }
  for (const flags of [[true,false,false],[false,true,false],[false,false,true]]) {
    useUpdates.setState({busy:updateBusy(...flags)});
    assert.equal(await checkUpdates(true), undefined);
  }
});
