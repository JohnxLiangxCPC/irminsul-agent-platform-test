import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, readFileSync } from "node:fs";
import http from "node:http";
import https from "node:https";
import { createInterface } from "node:readline";
import { text } from "node:stream/consumers";
import { chromium } from "playwright-core";
import { skillDrafts, skillReviews, skillRevocation } from "./skills.mjs";
import { authorize, exchange, issuer, publicKey } from "./idp.mjs";

const portal = "https://portal.test";
const studio = "https://studio.test";
const sitePorts = new Map();
const stop = [];
const listen = async server => {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address().port;
};

const evidence = process.argv[3] === "evidence" ? await import("./evidence.mjs") : null;
const interactions = process.argv[3] === "v22";
const scope = interactions || process.argv[3] === "v21";
const workflowGateway = process.argv[3] === "w04" ? JSON.parse(process.env.W04_GATEWAY) : null;
delete process.env.W04_GATEWAY;
const tracking = Boolean(workflowGateway) || Boolean(evidence) || scope || process.argv[3] === "v20";
const tasks = tracking || process.argv[3] === "v19";
const catalog = tasks || process.argv[3] === "v18";
const portalDb = process.env.IRMINSUL_PORTAL_DATABASE_URL;
const studioDb = process.env.IRMINSUL_STUDIO_DATABASE_URL;
delete process.env.IRMINSUL_PORTAL_DATABASE_URL;
delete process.env.IRMINSUL_STUDIO_DATABASE_URL;
async function api(mode, origin, tokenPort, project = "review", gateway) {
  const variable = "IRMINSUL_" + mode.toUpperCase() + "_DATABASE_URL";
  const args = [process.argv[2], "serve", "--mode", mode, "--bind", "127.0.0.1:0"];
  const options = {
    env: {
      OTEL_TRACES_EXPORTER: "none",
      [variable]: mode === "portal" ? portalDb : studioDb,
      ...(gateway ? { IRMINSUL_TEST_AGENT_GATEWAY: JSON.stringify(gateway) } : {}),
      IRMINSUL_TEST_OIDC: JSON.stringify({
        issuer, publicKey, portalOrigin: portal, studioOrigin: studio,
        tokenAddress: "127.0.0.1:" + tokenPort, tenant: workflowGateway ? "demo" : "north", project,
      }),
    },
    stdio: ["ignore", "pipe", "inherit"],
  };
  let child;
  if (evidence) {
    const observed = evidence.monitor(args, options, [Number(new URL(portalDb).port),
      tokenPort, Number(gateway.address.split(":")[1])]);
    child = observed.child;
    stop.push(observed.finish);
  } else {
    child = spawn(args[0], args.slice(1), options);
    stop.push(() => child.kill());
  }
  const lines = createInterface({ input: child.stdout });
  const { value } = await lines[Symbol.asyncIterator]().next();
  const port = /^Listening on 127\.0\.0\.1:(\d+)$/.exec(value)?.[1];
  assert.ok(port, "API startup failed");
  sitePorts.set(origin, Number(port));
}

function direct(origin, path, headers = {}, body) {
  return new Promise((resolve, reject) => {
    const request = http.request({
      hostname: "127.0.0.1", port: sitePorts.get(origin), path,
      headers: { host: new URL(origin).host, ...headers }, method: body === undefined ? "GET" : "POST",
    }, async res => resolve({ status: res.statusCode, headers: res.headers, body: await text(res) }));
    request.on("error", reject);
    request.end(body);
  });
}

async function callbacks() {
  const start = "/auth/login?provider=test";
  for (const path of [start + "&returnTo=//other.test", start + "&provider=test", "/auth/login?provider=unknown"]) {
    assert.equal((await direct(portal, path)).status, 400);
  }
  assert.equal((await direct(portal, start, { host: "other.test" })).status, 403);
  for (const fault of ["state", "nonce", "expired", "issuer", "audience", "signature", "pkce", "subject", "pairwise"]) {
    const login = await direct(portal, start);
    assert.equal(login.status, 303);
    const cookie = login.headers["set-cookie"][0].split(";")[0];
    const url = new URL(authorize(login.headers.location, fault));
    if (fault === "state") url.searchParams.set("state", "another-state");
    const path = url.pathname + url.search;
    const reply = await direct(portal, path, { cookie });
    assert.equal(reply.status, ["subject", "pairwise"].includes(fault) ? 403 : 400, fault);
    assert.match(reply.body, /返回登入頁/);
    assert.doesNotMatch(reply.body, /fixture-secret|user-portal|@example/);
    assert.equal((await direct(portal, path, { cookie })).status, 400);
  }
  console.log("V17 rejected invalid callbacks, replay, cross-client subjects and open redirects");
}

let nextSubject;
function proxy(req, res) {
  const origin = "https://" + req.headers.host;
  if (origin === issuer && req.url.startsWith("/authorize?")) {
    assert.ok(!req.headers.cookie);
    const location = authorize(issuer + req.url, nextSubject);
    nextSubject = undefined;
    return res.writeHead(303, { location, "cache-control": "no-store" }).end();
  }
  if (!sitePorts.has(origin)) return res.writeHead(404).end();
  const page = origin === portal && /^\/(favorites|agents\/[\w.-]+|tasks(?:\/[\w-]+)?)$/.test(req.url);
  const asset = new Map([["/", ["index.html", "text/html"]], ["/app.js", ["app.js", "text/javascript"]],
    ["/app.css", ["app.css", "text/css"]]]).get(page ? "/" : req.url);
  if (asset) {
    const dir = origin === portal ? "portal" : "dashboard";
    return res.writeHead(200, { "content-type": asset[1] }).end(readFileSync(dir + "/dist/" + asset[0]));
  }
  const upstream = http.request({
    hostname: "127.0.0.1", port: sitePorts.get(origin), path: req.url, method: req.method, headers: req.headers,
  }, response => {
    res.writeHead(response.statusCode, response.headers);
    response.pipe(res);
  });
  upstream.on("error", () => res.writeHead(502).end());
  req.pipe(upstream);
}

async function login(page, site, origin, project = "review") {
  await page.goto(origin);
  const signIn = page.getByRole("link", { name: "使用 測試組織 登入" });
  if (interactions) {
    await signIn.waitFor();
    await page.keyboard.press("Tab");
    assert.ok(await signIn.evaluate(node => node.matches(":focus-visible")));
    await page.keyboard.press("Enter");
  } else await signIn.click();
  await page.getByRole("button", { name: "登出" }).waitFor();
  assert.equal(page.url(), origin + "/");
  const cookies = await page.context().cookies(origin);
  assert.equal(cookies.length, 1);
  const [cookie] = cookies;
  assert.equal(cookie.name, "__Host-irminsul-" + site);
  assert.equal(cookie.domain, new URL(origin).hostname);
  assert.ok(cookie.secure && cookie.httpOnly && cookie.path === "/" && cookie.sameSite === "Lax");
  assert.deepEqual(await page.evaluate(() => [document.cookie, localStorage.length, sessionStorage.length]), ["", 0, 0]);
  const value = cookie.name + "=" + cookie.value;
  const path = site === "portal" ? "/portal/v1/me" : "/api/v1/me";
  const me = await direct(origin, path, { cookie: value });
  assert.equal(me.status, 200);
  assert.equal(me.headers["cache-control"], "no-store");
  assert.doesNotMatch(me.body, /fixture-secret|id_token|access_token|@example|user-portal|user-studio/);
  const account = JSON.parse(me.body);
  assert.deepEqual(account.capabilities, tracking ? ["discover", "submit", "history", "cancel"] : tasks ? ["discover", "submit"] : catalog ? ["discover"] : []);
  assert.equal(account.workspace, project);
  const headers = { cookie: value, origin, "x-csrf-token": account.csrfToken };
  if (site === "portal" && !tasks) {
    const denied = await direct(origin, "/portal/v1/tasks", {
      ...headers, "idempotency-key": "discovery-only", "content-type": "application/json",
    }, JSON.stringify({ agentId: "report", input: "summary" }));
    assert.equal(denied.status, 403);
  }
  return headers;
}

async function isolatedSession(browser, errors) {
  const context = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: "block" });
  context.on("page", page => page.on("pageerror", () => errors.push("page error")));
  await context.route("**/*", route => {
    const req = route.request();
    const url = new URL(req.url());
    if (![issuer, portal, studio].includes(url.origin) || url.pathname === "/token" || req.headers().authorization) {
      errors.push("unexpected browser destination");
      return route.abort();
    }
    return route.continue();
  });
  context.setDefaultTimeout(8000);
  return context;
}

async function checkBrowser(browser) {
  const errors = [];
  const context = await isolatedSession(browser, errors);
  const p = await context.newPage();
  const s = await context.newPage();
  await p.goto(portal + "/auth/callback?code=bad&state=bad");
  await p.getByRole("link", { name: "返回登入頁" }).click();
  await p.getByRole("link", { name: "使用 測試組織 登入" }).waitFor();
  const user = await login(p, "portal", portal);
  await p.getByText("入口使用者", { exact: true }).waitFor();
  assert.equal((await context.cookies(studio)).length, 0);
  const author = await login(s, "studio", studio);
  assert.notEqual(user.cookie, author.cookie);
  const drafts = "/api/v1/agents";
  const draft = readFileSync("spec/fixtures/pr-summarizer.yaml", "utf8");
  const key = { "idempotency-key": "00000000-0000-4000-8000-000000000017" };
  assert.equal((await direct(portal, drafts, user, draft)).status, 404);
  assert.equal((await direct(portal, "/portal/v1/tasks", user, "")).status, 400);
  for (const path of ["/api/v1/releases", "/api/v1/connections/test"]) {
    assert.equal((await direct(portal, path, user, "")).status, 404);
  }
  const forged = user.cookie.replace("irminsul-portal", "irminsul-studio");
  assert.equal((await direct(studio, "/api/v1/me", { cookie: forged })).status, 401);
  for (const headers of [
    { ...user, origin: studio }, { ...user, origin: studio, cookie: forged },
    { ...author, origin: portal }, { origin: studio, cookie: author.cookie },
  ]) assert.equal((await direct(studio, drafts, { ...headers, ...key }, draft)).status, 403);
  const created = await direct(studio, drafts, { ...author, ...key }, draft);
  assert.equal(created.status, 201);
  // This profile has no catalog adapter. Only scoped history should be available here.
  const agentId = JSON.parse(created.body).agent_id;
  async function historyFor(page) {
    await page.getByRole("button", { name: "查詢變更紀錄" }).click();
    const dialog = page.getByRole("dialog", { name: "Agent 變更紀錄" });
    await dialog.getByLabel("Agent ID").fill(agentId);
    await dialog.getByRole("button", { name: "查詢", exact: true }).click();
    return dialog;
  }
  const history = await historyFor(s);
  await history.getByText(/author-17/).waitFor();
  assert.equal(await history.getByRole("button", { name: "開啟草稿" }).count(), 0);
  await history.getByRole("button", { name: "關閉紀錄" }).click();
  const workflow = "/api/v1/workflows/drafts/revise-guide";
  assert.equal((await direct(portal, workflow, user)).status, 404);
  assert.equal((await direct(studio, workflow, { cookie: author.cookie })).status, 401);
  assert.equal((await direct(studio, workflow, { ...author, "x-csrf-token": "stale" })).status, 401);
  // This north/review identity has no demo sandbox grant.
  assert.equal((await direct(studio, workflow, author)).status, 403);
  const skill = readFileSync("spec/fixtures/skills/code-review.json", "utf8");
  const json = { ...key, "content-type": "application/json" };
  const draftPath = "/api/v1/skills/code-review/draft";
  assert.equal((await direct(portal, "/api/v1/skills", { ...user, ...json }, skill)).status, 404);
  assert.equal((await direct(studio, "/api/v1/skills", { ...author, ...json, "x-csrf-token": "invalid" }, skill)).status, 403);
  assert.equal((await direct(studio, "/api/v1/skills", { ...author, ...json }, skill)).status, 201);
  assert.equal((await direct(studio, draftPath, { ...author, "x-csrf-token": "stale" })).status, 401);
  const staged = await direct(studio, draftPath, author);
  assert.equal(staged.status, 200);
  assert.equal(staged.headers["cache-control"], "no-store");
  assert.deepEqual(JSON.parse(staged.body).package, JSON.parse(skill));
  await skillDrafts(s, skill);
  const isolated = await isolatedSession(browser, errors);
  const peer = await isolated.newPage();
  nextSubject = "peer";
  const reviewer = await login(peer, "studio", studio);
  assert.equal(nextSubject, undefined);
  const denied = await historyFor(peer);
  await denied.getByText("查無可讀取的變更紀錄。").waitFor();
  assert.equal(await denied.getByRole("listitem").count(), 0);
  await denied.getByRole("button", { name: "關閉紀錄" }).click();
  const queue = "/api/v1/skill-submissions";
  assert.equal((await direct(portal, queue, user)).status, 404);
  assert.equal((await direct(studio, queue, { ...reviewer, "x-csrf-token": "stale" })).status, 401);
  assert.equal((await direct(studio, draftPath, reviewer)).status, 403);
  const versions = "/api/v1/skills/code-review/versions";
  assert.equal((await direct(portal, versions, user)).status, 404);
  assert.deepEqual(JSON.parse((await direct(studio, versions, reviewer)).body), []);
  await skillReviews(s, peer);
  const admitted = await direct(studio, versions, reviewer);
  assert.equal(admitted.headers["cache-control"], "no-store");
  assert.deepEqual(JSON.parse(admitted.body).map(row => row.revision), [6, 5]);
  const revoke = versions + "/1.2.0/revoke";
  assert.equal((await direct(studio, revoke, { ...author, ...json, "x-csrf-token": "stale" }, "{}")).status, 403);
  assert.equal((await direct(studio, "/api/v1/skills/audit", { ...author, "x-csrf-token": "stale" })).status, 401);
  assert.equal((await direct(portal, "/api/v1/skills/audit", user)).status, 404);
  await skillRevocation(s, peer);
  assert.deepEqual(JSON.parse((await direct(studio, versions, reviewer)).body).map(row => row.revision), [6]);
  assert.equal((await direct(studio, versions + "/1.2.0?full=true", reviewer)).status, 404);
  await peer.getByRole("button", { name: "登出" }).click();
  await peer.getByRole("link", { name: "使用 測試組織 登入" }).waitFor();
  assert.equal((await direct(studio, queue, reviewer)).status, 401);
  await isolated.close();
  assert.equal((await direct(portal, draftPath, user)).status, 404);
  assert.equal((await direct(studio, draftPath, { cookie: forged })).status, 401);
  assert.equal((await direct(portal, "/auth/logout", { ...user, origin: studio }, "")).status, 403);
  assert.equal((await direct(portal, "/portal/v1/me", user)).status, 200);
  for (const [page, origin, path, headers] of [[p, portal, "/portal/v1/me", user], [s, studio, "/api/v1/me", author]]) {
    await page.getByRole("button", { name: "登出" }).click();
    await page.getByRole("link", { name: "使用 測試組織 登入" }).waitFor();
    assert.equal((await context.cookies(origin)).length, 0);
    assert.equal((await direct(origin, path, headers)).status, 401);
    if (page === p) assert.equal((await direct(studio, "/api/v1/me", author)).status, 200);
  }
  assert.equal((await direct(studio, drafts, { ...author, ...key }, draft)).status, 401);
  assert.deepEqual(errors, []);
  console.log("V17 verified separate HTTPS sessions, PKCE, CSRF, Studio-only writes and server logout");
}

const tokens = http.createServer(exchange);
const pem = execFileSync("openssl", ["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1",
  "-nodes", "-subj", "/CN=portal.test", "-days", "1", "-keyout", "-", "-out", "-"], { encoding: "utf8" });
const ingress = https.createServer({ key: pem, cert: pem }, proxy);
let browser;
try {
  const port = await listen(tokens);
  if (!catalog) {
    await api("portal", portal, port);
    await api("studio", studio, port);
    await callbacks();
  }
  const webPort = await listen(ingress);
  const executablePath = ["/usr/bin/google-chrome", "/usr/bin/chromium"].find(existsSync);
  assert.ok(executablePath);
  browser = await chromium.launch({ executablePath, args: [
    "--no-proxy-server", "--host-resolver-rules=MAP *.test 127.0.0.1:" + webPort,
  ] });
  if (catalog) {
    const verify = workflowGateway ? (await import("./w04.mjs")).verifyWorkflow :
      evidence ? evidence.verifyEvidence :
      interactions ? (await import("./v22.mjs")).verifyInteractions :
      scope ? (await import("./v21.mjs")).verifyScope :
      tracking ? (await import("./v20.mjs")).verifyTracking :
      tasks ? (await import("./v19.mjs")).verifySubmission : (await import("./v18.mjs")).verifyCatalog;
    await verify(browser, {
      portal, issuer, listen, direct, workflowGateway,
      deploy: (project, gateway) => api("portal", portal, port, project, gateway),
      login: (page, project) => login(page, "portal", portal, project),
    });
  } else await checkBrowser(browser);
} finally {
  await browser?.close();
  tokens.close();
  ingress.close();
  for (const finish of stop) await finish();
}
