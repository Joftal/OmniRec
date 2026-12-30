// Only refresh the dates on the original authenticated stable release.
import { createPrivateKey, createPublicKey, sign, verify } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
const [input, output] = process.argv.slice(2);
const { OMNIREC_UPDATE_PUBLIC_KEY: expected, OMNIREC_UPDATE_PRIVATE_KEY: pem, VERSION } = process.env;
const key = createPrivateKey(pem);
const pub = createPublicKey(key);
const { payload, signature } = JSON.parse(readFileSync(input, "utf8"));
if (pub.asymmetricKeyType !== "ed25519" ||
  Buffer.from(pub.export({format:"jwk"}).x,"base64url").toString("base64") !== expected ||
  !verify(null, Buffer.from(payload), pub, Buffer.from(signature, "base64"))) {
  throw Error("Original metadata is not authentic");
}
const m = JSON.parse(payload);
if (m.channel !== "stable" || m.protocol !== 1 || m.version !== VERSION || !/^\d+\.\d+\.\d+$/.test(VERSION)) {
  throw Error("Unexpected stable release");
}
const issued = Math.floor(Date.now()/1000);
if (issued <= m.issued) throw Error("Invalid renewal time");
const renewed = JSON.stringify({...m, issued, expires:issued+90*86400});
writeFileSync(output, JSON.stringify({payload:renewed, signature:sign(null,Buffer.from(renewed),key).toString("base64")}),{flag:"wx"});
