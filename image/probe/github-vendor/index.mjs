// lambox's GitHub token vendor (docs/design/CREDENTIAL-BROKER.md §4.2, §15). Test deployment:
// lmv-probe-github-vendor, created by image/probe/iam/create-github-vendor.sh.
//
// lambox-init invokes it with the VM's execution role, with
// {host, repositories, permissions, session, microvm_id}. It signs a JWT as the GitHub App whose
// id and private key are in the secret LAMBOX_GITHUB_APP_SECRET, finds the App's installation on
// the repositories' owner, and asks GitHub for an installation token limited to those
// repositories and permissions. It answers {username, password, expires_at} or {error}.
// The private key never leaves this function, and no token is logged.

import { createSign } from "node:crypto";
import { GetSecretValueCommand, SecretsManagerClient } from "@aws-sdk/client-secrets-manager";

const API = "https://api.github.com";
const NAME = /^[A-Za-z0-9_.-]+$/;
const secrets = new SecretsManagerClient({});
let app; // {app_id, private_key}, read once per sandbox
const installations = new Map(); // owner -> installation id

async function loadApp() {
  if (!app) {
    const out = await secrets.send(new GetSecretValueCommand({ SecretId: process.env.LAMBOX_GITHUB_APP_SECRET }));
    app = JSON.parse(out.SecretString);
  }
  return app;
}

const b64url = (data) => Buffer.from(data).toString("base64url");

function appJwt({ app_id, private_key }) {
  const now = Math.floor(Date.now() / 1000);
  const head = b64url(JSON.stringify({ alg: "RS256", typ: "JWT" }));
  // GitHub allows at most 10 minutes; iat is set back a minute for clock drift.
  const body = b64url(JSON.stringify({ iat: now - 60, exp: now + 540, iss: String(app_id) }));
  const sig = createSign("RSA-SHA256").update(`${head}.${body}`).sign(private_key, "base64url");
  return `${head}.${body}.${sig}`;
}

async function github(method, path, jwt, body) {
  const res = await fetch(`${API}${path}`, {
    method,
    headers: {
      Authorization: `Bearer ${jwt}`,
      Accept: "application/vnd.github+json",
      "X-GitHub-Api-Version": "2022-11-28",
      "User-Agent": "lambox-github-vendor",
    },
    body: body && JSON.stringify(body),
    signal: AbortSignal.timeout(8000),
  });
  const doc = await res.json().catch(() => ({}));
  if (!res.ok) throw new Error(`GitHub ${res.status} on ${method} ${path}: ${doc.message ?? "no message"}`);
  return doc;
}

function check(event) {
  if (event.host !== "github.com") throw new Error(`this vendor serves github.com, not ${event.host}`);
  const repos = event.repositories ?? [];
  if (repos.length === 0) throw new Error("no repositories");
  const pairs = repos.map((r) => r.split("/"));
  if (pairs.some((p) => p.length !== 2 || !p.every((x) => NAME.test(x)))) throw new Error("repositories are owner/name");
  const owners = new Set(pairs.map(([o]) => o.toLowerCase()));
  if (owners.size !== 1) throw new Error("one token covers one owner's repositories; list one owner per session host");
  const permissions = event.permissions && Object.keys(event.permissions).length ? event.permissions : { contents: "read" };
  return { owner: pairs[0][0], names: pairs.map(([, n]) => n), permissions };
}

export async function handler(event) {
  const who = { session: event.session, microvm_id: event.microvm_id, repositories: event.repositories, permissions: event.permissions };
  try {
    const { owner, names, permissions } = check(event);
    const jwt = appJwt(await loadApp());
    let id = installations.get(owner.toLowerCase());
    if (!id) {
      id = (await github("GET", `/repos/${owner}/${names[0]}/installation`, jwt)).id;
      installations.set(owner.toLowerCase(), id);
    }
    const tok = await github("POST", `/app/installations/${id}/access_tokens`, jwt, { repositories: names, permissions });
    console.log(JSON.stringify({ minted: true, ...who, granted: tok.permissions, expires_at: tok.expires_at }));
    return { username: "x-access-token", password: tok.token, expires_at: tok.expires_at };
  } catch (e) {
    console.log(JSON.stringify({ minted: false, ...who, error: e.message }));
    return { error: e.message };
  }
}
