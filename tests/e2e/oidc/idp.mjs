import assert from "node:assert/strict";
import { createHash, generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { text } from "node:stream/consumers";

export function provider(issuer, clients, privateKey) {
  const b64 = data => Buffer.from(JSON.stringify(data)).toString("base64url");
  const codes = new Map();

  // In-memory test provider. Register a separate pairwise subject for each client.
  function authorize(location, fault) {
    const url = new URL(location);
    const q = url.searchParams;
    assert.equal(url.origin, issuer);
    assert.equal(url.pathname, "/authorize");
    assert.equal(q.get("response_type"), "code");
    assert.equal(q.get("scope"), "openid");
    assert.equal(q.get("code_challenge_method"), "S256");
    for (const key of ["nonce", "state", "code_challenge"]) assert.equal(q.get(key)?.length, 43);
    const client = q.get("client_id");
    assert.ok(Object.hasOwn(clients, client));
    assert.equal(q.get("redirect_uri"), clients[client]);
    const code = randomBytes(32).toString("base64url");
    codes.set(code, { q, fault });
    return clients[client] + "?" + new URLSearchParams({ code, state: q.get("state") });
  }

  async function exchange(req, res) {
    const data = new URLSearchParams(await text(req));
    const code = data.get("code");
    const grant = codes.get(code);
    codes.delete(code);
    if (!grant || req.method !== "POST" || req.url !== "/token") return res.writeHead(400).end();
    const { q, fault } = grant;
    const client = data.get("client_id");
    const challenge = createHash("sha256").update(data.get("code_verifier")).digest("base64url");
    if (client !== q.get("client_id") || data.get("redirect_uri") !== clients[client] ||
        data.get("grant_type") !== "authorization_code" || challenge !== q.get("code_challenge") ||
        fault === "pkce") return res.writeHead(400).end();
    const now = Math.floor(Date.now() / 1000);
    const claims = {
      iss: issuer, aud: client, sub: client.replace("irminsul-", "user-"),
      email: "shared@example.invalid", nonce: q.get("nonce"), exp: now + 120, iat: now,
    };
    if (fault === "expired") claims.exp = now - 1;
    if (fault === "nonce") claims.nonce = "different";
    if (fault === "issuer") claims.iss = "https://other.test";
    if (fault === "audience") claims.aud = "irminsul-studio";
    if (fault === "subject") claims.sub = "unknown";
    if (fault === "peer") claims.sub = "user-peer";
    if (fault === "pairwise") claims.sub = "user-studio";
    const header = { alg: "EdDSA", typ: "JWT" };
    const signed = b64(header) + "." + b64(claims);
    const sig = sign(null, Buffer.from(signed), privateKey);
    if (fault === "signature") sig[0] ^= 1;
    res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({
      id_token: signed + "." + sig.toString("base64url"), token_type: "Bearer", access_token: "fixture-secret",
    }));
  }

  return { authorize, exchange };
}

const keys = generateKeyPairSync("ed25519");
export const publicKey = keys.publicKey.export({ format: "jwk" }).x;
export const issuer = "https://idp.test";
export const clients = {
  "irminsul-portal": "https://portal.test/auth/callback",
  "irminsul-studio": "https://studio.test/auth/callback",
};

export const { authorize, exchange } = provider(issuer, clients, keys.privateKey);
