// A stand-in for the credential broker (docs/design/CREDENTIAL-BROKER.md), for the Claude Code
// prototype only. Runs as root, outside the agent's reach. Serves the execution role's
// credentials in the container-credentials format (what AWS SDKs read from
// AWS_CONTAINER_CREDENTIALS_FULL_URI) to callers that present the token from the file named by
// argv[3]. Not the broker: no per-session role, no session policy, one token for every caller.
//
//   node broker-shim.mjs <port> <token-file> <group>
//
// Never shipped.

import { randomBytes } from "node:crypto";
import { chownSync, writeFileSync } from "node:fs";
import http from "node:http";
import { execFileSync } from "node:child_process";

const [port, tokenFile, group] = process.argv.slice(2);
const MD = "http://169.254.169.254";
const token = randomBytes(24).toString("hex");
// Readable by root and the agent's group only.
writeFileSync(tokenFile, token, { mode: 0o640 });
const gid = Number(execFileSync("getent", ["group", group]).toString().split(":")[2]);
chownSync(tokenFile, 0, gid);

let cached;
async function credentials() {
  if (cached && Date.parse(cached.Expiration) - Date.now() > 5 * 60_000) return cached;
  const t = await (await fetch(`${MD}/latest/api/token`, { method: "PUT", headers: { "X-aws-ec2-metadata-token-ttl-seconds": "300" } })).text();
  const h = { "X-aws-ec2-metadata-token": t };
  const role = (await (await fetch(`${MD}/latest/meta-data/iam/security-credentials/`, { headers: h })).text()).trim();
  const doc = await (await fetch(`${MD}/latest/meta-data/iam/security-credentials/${role}`, { headers: h })).json();
  cached = { AccessKeyId: doc.AccessKeyId, SecretAccessKey: doc.SecretAccessKey, Token: doc.Token, Expiration: doc.Expiration };
  return cached;
}

let served = 0;
http
  .createServer(async (req, res) => {
    if (req.headers.authorization !== token) {
      res.writeHead(403).end("forbidden");
      return;
    }
    try {
      const body = JSON.stringify(await credentials());
      served += 1;
      res.writeHead(200, { "content-type": "application/json" }).end(body);
    } catch (e) {
      res.writeHead(500).end(String(e));
    }
  })
  .listen(Number(port), "127.0.0.1", () => console.log(`broker-shim listening on 127.0.0.1:${port}`));

process.on("SIGUSR1", () => console.log(`broker-shim served ${served} requests`));
