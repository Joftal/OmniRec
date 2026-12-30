import { strict as assert } from "node:assert";
import { execFileSync } from "node:child_process";
import { generateKeyPairSync, sign, verify } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { createServer } from "vite";

async function reminderStore(t) {
  const storage = new Map();
  globalThis.localStorage = { getItem: k => storage.get(k) ?? null, setItem: (k,v) => storage.set(k,v) };
  const server = await createServer({
    configFile: false, appType: "custom",
    server: { middlewareMode: true, hmr: false, ws: false, watch: null },
    optimizeDeps: { noDiscovery: true },
    plugins: [{name:"fake-update-ipc",load(id) {
      if(id.endsWith("/lib/ipc.ts")) return `
        export const isTauri=()=>true;
        export const appCheckUpdate=async()=>({source:"github",latestVersion:"0.3.0",hasUpdate:true});
      `;
    }}],
  });
  t.after(async()=>{delete globalThis.localStorage;await server.close();});
  return server.ssrLoadModule("/src/features/settings/updateStore.ts");
}

test("automatic checks honor opt-out and deferral does not falsify version information", async t => {
  const {useUpdates,checkUpdates,deferUpdate,preference} = await reminderStore(t);
  preference("resume","pause:0.3.0");
  useUpdates.setState({automatic:false});
  await checkUpdates(false);
  assert.equal(useUpdates.getState().result,null);
  assert.equal((await checkUpdates(true)).hasUpdate,true);
  useUpdates.setState({automatic:true});
  for(const skip of [false,true]) {
    deferUpdate("0.3.0",skip);
    preference("checked","0");
    assert.equal(await checkUpdates(false),undefined);
    assert.equal(useUpdates.getState().result.hasUpdate,true);
    assert.equal((await checkUpdates(true)).latestVersion,"0.3.0");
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
  assert.equal(await checkUpdates(false), undefined);
  assert.equal(Number(preference("checked")), now);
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
      if (id.endsWith("/lib/ipc.ts")) return "export const isTauri=()=>true; export const appCheckUpdate=async()=>globalThis.testUpdateRequest()";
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
    assert.equal(preference("checked"), "");
    now += delay * minute - 1;
    await checkUpdates(false);
    assert.equal(calls,before);
    response = latest;
    now += 1;
    assert.equal(await checkUpdates(false), latest);
    assert.equal(calls,before+1);
    assert.equal(preference("retry"), "");
  }
  for (const flags of [[true,false,false],[false,true,false],[false,false,true]]) {
    useUpdates.setState({busy:updateBusy(...flags)});
    assert.equal(await checkUpdates(true), undefined);
  }
});
