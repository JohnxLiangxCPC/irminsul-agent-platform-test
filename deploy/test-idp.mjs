import { createServer } from "node:http";
import { readFileSync } from "node:fs";
import { createPrivateKey } from "node:crypto";
import { provider } from "./idp.mjs";

if (process.env.BOUNDARY !== "fixture" || process.env.IRMINSUL_MODE !== "development") {
  throw new Error("development only");
}
const issuer = "https://idp.localhost:8310";
const { authorize, exchange } = provider(issuer, {
  "irminsul-portal": "https://portal.localhost:8321/auth/callback",
  "irminsul-studio": "https://studio.localhost:8310/auth/callback",
}, createPrivateKey(readFileSync("/run/secrets/oidc.key")));

createServer(async (req, res) => {
  res.setHeader("cache-control", "no-store");
  try {
    if (req.method === "GET" && req.url === "/readyz") return res.end();
    if (req.method === "GET" && req.url.startsWith("/authorize?")) {
      return res.writeHead(303, { location: authorize(issuer + req.url) }).end();
    }
    if (req.method === "POST" && req.url === "/token") return await exchange(req, res);
  } catch {
    return res.writeHead(400).end();
  }
  res.writeHead(404).end();
}).listen(8400, "0.0.0.0");
