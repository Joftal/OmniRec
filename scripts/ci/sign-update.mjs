// Sign the exact UTF-8 bytes consumed by the desktop client. Never put the
// signing key in a build job, the archive, command line or release metadata.
import { createHash, createPrivateKey, createPublicKey, sign } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const { VERSION: version, OMNIREC_UPDATE_PRIVATE_KEY: pem, OMNIREC_UPDATE_PUBLIC_KEY: expected } = process.env;
if (!/^\d+\.\d+\.\d+(?:-[a-zA-Z0-9.-]+)?$/.test(version ?? "")) throw Error("Invalid version");
const key = createPrivateKey(pem);
const pub = createPublicKey(key).export({format:"jwk"});
if (pub.crv !== "Ed25519" || Buffer.from(pub.x, "base64url").toString("base64") !== expected)
  throw Error("The release signing key does not match the client public key");
const root = process.argv[2] ?? "release-assets";
const assets = ["Windows-x64-setup.exe", "macOS-arm64.dmg"].map(suffix => {
  const name = `OmniRec-v${version}-${suffix}`;
  const content = readFileSync(join(root, name));
  if (!content.length || content.length > 512 * 1024 ** 2) throw Error("Invalid package size");
  return { name, size: content.length, sha256: createHash("sha256").update(content).digest("base64") };
});
const issued = Math.floor(Date.now()/1000);
const payload = JSON.stringify({
  protocol: 1, version, channel: version.includes("-") ? "preview" : "stable",
  issued, expires: issued + 90 * 86400, assets,
  notes: process.argv[3] ? readFileSync(process.argv[3], "utf8").slice(0, 24000) : "",
});
writeFileSync(join(root, "update.json"), JSON.stringify({
  payload, signature: sign(null, Buffer.from(payload), key).toString("base64"),
}), {flag:"wx"});
