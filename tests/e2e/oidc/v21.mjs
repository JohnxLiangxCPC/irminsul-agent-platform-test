import assert from "node:assert/strict";
import { randomBytes, randomUUID } from "node:crypto";
import http from "node:http";
import { authorize } from "./idp.mjs";

const base = "/portal/v1";
const tasks = base + "/tasks";
const member = "00000000-0000-4000-8000-000000000021";
const peer = "00000000-0000-4000-8000-000000000022";
const card = { name: "review", displayName: "程式碼審閱", description: "測試",
  defaultInputModes: ["text/plain"], supportedInterfaces: [
    { protocolVersion: "1.0", protocolBinding: "JSONRPC", url: "https://hidden.invalid" },
  ] };

export async function verifyScope(browser, { portal, listen, deploy, login, direct }) {
  const grant = (subject, project = "review") => ({
    tenant: "north", project, subject, token: randomBytes(32).toString("base64url"),
    submit: true, manage: true, expiresAt: Math.floor(Date.now() / 1000) + 600,
  });
  const owner = grant(member);
  const colleague = grant(peer);
  const other = grant(member, "other");
  const replacement = grant(member);
  const grants = [owner, colleague, other, replacement];
  let revoked = false;
  let revokeOnRead = false;
  let submits = 0;
  let reads = 0;
  const errors = [];
  const gateway = http.createServer((req, res) => {
    res.setHeader("x-fixture-revision", "agent-tasks-v1");
    res.setHeader("content-type", "application/json");
    const caller = grants.find(g => req.headers.authorization === "Bearer " + g.token);
    if (!caller || req.headers.cookie || req.headers["x-csrf-token"]) {
      errors.push("wrong credentials");
      return res.writeHead(401).end();
    }
    if (req.method === "GET" && req.url === "/api/v1/agents") {
      if (caller === owner && revoked) return res.writeHead(401).end();
      return res.end(JSON.stringify({ data: [card] }));
    }
    const projection = { schema_version: 1, org_id: "north", project_id: "review",
      agent_id: "review", task_id: "platform-21", version: 1, state: "working" };
    if (caller === owner && !revoked && req.method === "POST" && req.url === "/api/v1/tasks") {
      submits++;
      return res.writeHead(202).end(JSON.stringify(projection));
    }
    if (caller === owner && !revoked && req.method === "GET" && req.url === "/api/v1/tasks/platform-21") {
      reads++;
      if (revokeOnRead) revoked = true;
      return res.end(JSON.stringify({ ...projection, version: 2, state: "completed",
        answer: "owner-only", memory: "private-memory", cost_pending: true }));
    }
    errors.push("unauthorized task operation reached the gateway");
    res.writeHead(403).end();
  });
  const port = await listen(gateway);
  const start = (...grants) => deploy(grants[0].project, { address: "127.0.0.1:" + port, grants });
  // Two independent OIDC subjects share the same email claim.
  const signIn = async fault => {
    const begin = await direct(portal, "/auth/login?provider=test");
    const callback = new URL(authorize(begin.headers.location, fault));
    const ok = await direct(portal, callback.pathname + callback.search, {
      cookie: begin.headers["set-cookie"][0].split(";")[0],
    });
    assert.equal(ok.status, 303);
    const cookie = ok.headers["set-cookie"].find(value => value.startsWith("__Host-irminsul-portal=")).split(";")[0];
    const me = await direct(portal, base + "/me", { cookie });
    assert.equal(me.status, 200);
    const account = JSON.parse(me.body);
    assert.equal(account.subject, fault === "peer" ? peer : member);
    return { cookie, origin: portal, "x-csrf-token": account.csrfToken };
  };
  const request = (headers, path, body, key = randomUUID()) => direct(portal, path, {
    ...headers, "content-type": "application/json", "idempotency-key": key,
  }, body);
  const denied = async (response, code) => {
    const result = await response;
    assert.equal(result.status, code);
    assert.equal(result.headers["cache-control"], "no-store");
    assert.doesNotMatch(result.body, /owner-only|private-memory|platform-21|costPending|activity|agentName/);
    return result.body;
  };
  const context = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: "block" });
  try {
    await start(owner, colleague);
    const page = await context.newPage();
    page.setDefaultTimeout(12000);
    page.on("pageerror", () => errors.push("browser error"));
    const alice = await login(page, "review");
    const bob = await signIn("peer");
    const key = randomUUID();
    const input = JSON.stringify({ agentId: "review", input: "owner-only" });
    const accepted = await request(alice, tasks, input, key);
    assert.equal(accepted.status, 202);
    const { ref } = JSON.parse(accepted.body);
    const detail = tasks + "/" + ref;
    const cancel = detail + "/cancel";
    const history = async headers => {
      const result = await direct(portal, tasks, headers);
      assert.equal(result.status, 200);
      assert.deepEqual(JSON.parse(result.body), { tasks: [] });
    };
    const foreign = async headers => {
      await history(headers);
      const missing = await denied(direct(portal, tasks + "/" + randomUUID(), headers), 404);
      assert.equal(await denied(direct(portal, detail, headers), 404), missing);
      assert.equal(await denied(request(headers, cancel, ""), 404), missing);
      await denied(direct(portal, detail + "/export", headers), 404);
      await denied(direct(portal, base + "/memory/" + ref, headers), 404);
      await denied(request(headers, base + "/sessions/" + ref + "/reset", "{}"), 404);
    };

    await page.goto(portal + "/tasks/" + ref);
    await page.getByText("owner-only").waitFor();
    assert.doesNotMatch(await page.content(), /private-memory|platform-21/);
    await foreign(bob);
    await denied(direct(portal, detail + "?export=true", alice), 400);
    await denied(direct(portal, detail + "?project=other", alice), 400);
    await denied(request(alice, tasks, JSON.stringify({ ...JSON.parse(input), sessionId: "private-memory" })), 400);

    // Another tab replaced the shared cookie. The old view must discard the
    // result and all in-memory state before rendering the new account.
    await context.addCookies([{ url: portal, name: "__Host-irminsul-portal",
      value: bob.cookie.split("=")[1], httpOnly: true, secure: true, sameSite: "Lax" }]);
    const stale = page.waitForResponse(r => r.url() === portal + detail && r.status() === 401);
    await page.evaluate(() => window.dispatchEvent(new Event("focus")));
    await stale;
    await page.getByText("林同事", { exact: true }).waitFor();
    await page.getByText(/無法存取這項任務/).waitFor();
    assert.doesNotMatch(await page.content(), /owner-only|private-memory|張小安/);
    await context.close();

    // Revoke between the authorized task GET and the final visibility check.
    const before = reads;
    revokeOnRead = true;
    await denied(direct(portal, detail, alice), 403);
    assert.equal(reads, before + 1);
    await denied(direct(portal, base + "/agents", alice), 403);
    await denied(direct(portal, tasks, alice), 403);
    await denied(direct(portal, detail, alice), 403);
    await denied(request(alice, cancel, ""), 403);
    await denied(request(alice, tasks, input, key), 403);
    await denied(direct(portal, detail + "/export", alice), 404);
    await denied(direct(portal, base + "/sessions", alice), 404);
    await denied(request(alice, base + "/memory/" + ref + "/forget", "{}"), 404);
    await denied(direct(portal, "/api/v1/sessions", alice), 404);
    await denied(direct(portal, "/api/v1/audit/export", alice), 404);

    await start(other);
    const second = await signIn();
    await foreign(second);
    await denied(direct(portal, detail, alice), 401);
    await start(replacement);
    const rotated = await signIn();
    await history(rotated);
    await denied(direct(portal, detail, rotated), 404);
    const reply = await denied(request(rotated, tasks, input, key), 503);
    assert.ok(!reply.includes(ref));
    assert.equal(JSON.parse(reply).code, "binding_changed");
    assert.equal(reads, before + 1);
    assert.equal(submits, 1);
    assert.deepEqual(errors, []);
    console.log("V21 verified two subjects, two projects, cookie replacement, revocation during lookup, blocked export and memory");
  } finally {
    await context.close();
    gateway.close();
  }
}
