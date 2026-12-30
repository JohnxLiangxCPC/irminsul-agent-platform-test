// Run from the repository root after building api and portal/dist.
import assert from "node:assert/strict";
import { execFileSync, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { chmodSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import https from "node:https";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { Readable } from "node:stream";
import { text } from "node:stream/consumers";
import { setTimeout as delay } from "node:timers/promises";
import { authorize, exchange, publicKey } from "./oidc/idp.mjs";

const postgres = "postgres:17-alpine@sha256:84962f84a57fd2e6333de040999ad81cb6497e10bbf428579955fec06c5db325";
const node = "node:24-alpine@sha256:deb5d6677935319519001805859a80efb24b45a7e9e291f574809f3b938eba6f";
const project = "portal-" + randomBytes(6).toString("hex");
const storage = project + "-storage", database = project + "-db";
const a = project + "-a", b = project + "-b";
const dir = mkdtempSync(join(tmpdir(), project + "-"));
const secret = name => join(dir, "portal." + name);
const password = randomBytes(32).toString("hex"), token = randomBytes(32).toString("hex");
const subject = "00000000-0000-4000-8000-000000000035";
const env = { ...process.env, COMPOSE_PROFILES: "", PORTAL_DB_NETWORK: storage, PORTAL_SECRET_DIR: dir,
  PORTAL_VERSION: a, PORTAL_API_VERSION: a, PORTAL_PORT: "0" };
const args = ["compose", "--env-file", "/dev/null", "-p", project, "-f", "deploy/portal-fixture.yaml", "--profile", "portal"];
const docker = (...cmd) => execFileSync("docker", cmd, { env, encoding: "utf8", timeout: 120000 }).trim();
const compose = (...cmd) => docker(...args, ...cmd);
const inspect = id => JSON.parse(docker("inspect", id))[0];
const id = service => compose("ps", "-q", service);
const sql = input => execFileSync("docker", ["exec", "-i", database, "psql", "-qAtX",
  "-v", "ON_ERROR_STOP=1", "-U", "postgres", "irminsul"], { input, encoding: "utf8", timeout: 30000 }).trim();
const clean = (...cmd) => spawnSync("docker", cmd, { env, stdio: "ignore", timeout: 30000 });

async function prepare() {
  console.log(docker("compose", "version"));
  assert.deepEqual(compose("config", "--services").split("\n").sort(), ["portal", "portal-api"]);
  for (const tag of [a, b]) {
    execFileSync("bash", ["deploy/build-portal.sh", tag], { timeout: 180000 });
  }
  execFileSync("openssl", ["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
    "-nodes", "-days", "1", "-subj", "/CN=portal.test", "-addext", "subjectAltName=DNS:portal.test",
    "-keyout", secret("key"), "-out", secret("crt")]);
  writeFileSync(secret("json"), JSON.stringify({ password, publicKey,
    gateway: { address: "127.0.0.1:9091", grants: [
      { tenant: "north", project: "review", subject, token, expiresAt: Math.floor(Date.now() / 1000) + 600 },
    ] } }));
  // Compose uses file binds. The private parent is 0700 and each service
  // gets only its own individual files, readable by its non-root UID.
  for (const suffix of ["key", "crt", "json"]) chmodSync(secret(suffix), 0o444);
  docker("network", "create", "--internal", storage);
  execFileSync("docker", ["run", "-d", "--rm", "--name", database, "--network", storage,
    "--network-alias", "portal-db", "--tmpfs", "/var/lib/postgresql/data",
    "-e", "POSTGRES_PASSWORD", "-e", "POSTGRES_DB=irminsul", postgres],
    { env: { ...env, POSTGRES_PASSWORD: randomBytes(32).toString("hex") }, timeout: 120000 });
  await eventually(() => docker("exec", database, "pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"));
  const files = readdirSync("migrations").filter(f => /^\d+_.*\.sql$/.test(f))
    .sort((x, y) => parseInt(x, 10) - parseInt(y, 10));
  sql(`CREATE ROLE irminsul_app NOLOGIN;
       CREATE ROLE irminsul_portal LOGIN PASSWORD '${password}';\n` +
    files.map(f => readFileSync("migrations/" + f, "utf8")).join("\n") +
    `\nINSERT INTO irminsul.portal_subjects (id,issuer,external_subject)
         VALUES ('${subject}','https://idp.test','user-portal');
       INSERT INTO irminsul.portal_memberships (tenant_id,project_id,site,subject_id,display_name)
         VALUES ('north','review','portal','${subject}','Test');`);
  console.log("Migrated external fixture storage. Studio login disabled.");
}

async function eventually(check) {
  for (let i = 0; ; i++) {
    try { return await check(); } catch (e) {
      if (i >= 50) throw e;
      await delay(500);
    }
  }
}

// Attach a test provider and discovery endpoint only to the API's
// loopback. Relay one code exchange via private pipes to the existing IdP.
async function fixtures(api) {
  const child = spawn("docker", ["run", "--rm", "-i", "--log-driver", "none", "--network", "container:" + api,
    "--name", project + "-fixtures", "--read-only", "--user", "65532", "--cap-drop", "ALL",
    node, "node", "--input-type=module", "-e", `
    import http from "node:http";
    import { createInterface } from "node:readline";
    import { text } from "node:stream/consumers";
    const input = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
    const auth = "Bearer " + (await input.next()).value;
    const directory = http.createServer((req, res) => {
      if (req.headers.authorization !== auth || req.headers.cookie || req.method !== "GET" ||
          req.url !== "/api/v1/agents") return res.writeHead(403).end();
      res.writeHead(200, { "content-type": "application/json", "x-fixture-revision": "agent-directory-v1" });
      res.end(JSON.stringify({ data: [{ name: "report", displayName: "Report", description: "Fixture",
        defaultInputModes: ["text/plain"], supportedInterfaces: [{ protocolVersion: "1.0",
          protocolBinding: "JSONRPC", url: "https://hidden.invalid" }] }] }));
    });
    const oidc = http.createServer(async (req, res) => {
      if (req.method !== "POST" || req.url !== "/token") return res.writeHead(400).end();
      console.log(await text(req));
      res.writeHead(200, { "content-type": "application/json" }).end((await input.next()).value);
    });
    directory.listen(9091, "127.0.0.1", () => oidc.listen(9090, "127.0.0.1", () => console.log("ready")));
  `], { stdio: ["pipe", "pipe", "inherit"] });
  child.stdin.write(token + "\n");
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const read = async seconds => {
    const line = await Promise.race([lines.next(), delay(seconds * 1000, null, { ref: false })]);
    assert.ok(line && !line.done, "fixture stopped or timed out");
    return line.value;
  };
  assert.equal(await read(90), "ready");
  return async () => {
    const req = Object.assign(Readable.from([await read(10)]), { method: "POST", url: "/token" });
    await exchange(req, {
      writeHead(status) { assert.equal(status, 200); return this; },
      end(body) { child.stdin.write(body + "\n"); },
    });
  };
}

let port;
function request(path, headers = {}, method = "GET") {
  return new Promise((resolve, reject) => {
    const req = https.request({ hostname: "127.0.0.1", port, path, method, agent: false,
      servername: "portal.test", ca: readFileSync(secret("crt")), headers: { host: "portal.test", ...headers } },
    async res => resolve({ status: res.statusCode, headers: res.headers, body: await text(res) }));
    req.setTimeout(8000, () => req.destroy(new Error("Portal request timeout")));
    req.on("error", reject);
    req.end();
  });
}

async function verifySite(tag) {
  port = Number(compose("port", "portal", "8443").split(":").at(-1));
  const home = await request("/");
  assert.equal(home.status, 200);
  assert.ok(home.body.includes(`name="release" content="${tag}"`));
  for (const route of ["/agents/report", "/tasks", "/favorites", "/tasks/abc"]) {
    assert.equal((await request(route)).body, home.body);
  }
  for (const asset of ["app.css", "app.js", "licenses.txt"]) {
    const reply = await request("/" + asset);
    assert.equal(reply.status, 200);
    assert.ok(reply.body === readFileSync("portal/dist/" + asset, "utf8"));
    assert.equal(reply.headers["cache-control"], "no-store");
  }
  for (const path of ["/api/v1/me", "/api/v1/drafts", "/admin", "/auth/settings", "/readyz", "/livez"]) {
    assert.equal((await request(path)).status, 404);
  }
  assert.equal((await request("/api/v1/drafts", {}, "POST")).status, 404);
  assert.equal((await request("/portal/v1/me", { host: "studio.test" })).status, 421);
  await eventually(async () => assert.equal((await request("/portal/v1/me")).status, 401));
}

async function login(api) {
  const answer = await fixtures(api);
  const start = await request("/auth/login?provider=test");
  assert.equal(start.status, 303);
  const url = new URL(authorize(start.headers.location));
  const flow = start.headers["set-cookie"][0].split(";")[0];
  const [reply] = await Promise.all([request(url.pathname + url.search, { cookie: flow }), answer()]);
  assert.equal(reply.status, 303);
  assert.equal(reply.headers.location, "/");
  const session = reply.headers["set-cookie"].find(v => v.startsWith("__Host-irminsul-portal="));
  assert.ok(session?.includes("Secure") && session.includes("HttpOnly"));
  return session.split(";")[0];
}

async function catalog(cookie, favorite) {
  const me = await request("/portal/v1/me", { cookie });
  assert.equal(me.status, 200);
  const account = JSON.parse(me.body);
  assert.deepEqual(account.capabilities, ["discover"]);
  const headers = { cookie, "x-csrf-token": account.csrfToken, origin: "https://portal.test" };
  const reply = await request("/portal/v1/agents", headers);
  assert.equal(reply.status, 200);
  assert.equal(JSON.parse(reply.body).agents[0].favorite, favorite);
  return headers;
}

function deploy(service) {
  compose("up", "-d", "--wait", "--wait-timeout", "45", ...(service ? ["--no-deps", service] : []));
  const web = id("portal"), api = id("portal-api");
  for (const [container, tag, files] of [[web, env.PORTAL_VERSION, ["portal.crt", "portal.key"]],
    [api, env.PORTAL_API_VERSION, ["portal.json"]]]) {
    const info = inspect(container);
    assert.equal(info.State.Health.Status, "healthy");
    assert.equal(info.Config.Labels["org.opencontainers.image.version"], tag);
    assert.equal(info.Image, inspect(info.Config.Image).Id);
    assert.ok(info.HostConfig.ReadonlyRootfs && Number(info.Config.User.split(":")[0]) > 0);
    assert.deepEqual(info.Mounts.filter(m => m.Type === "bind").map(m => m.Destination.split("/").at(-1)).sort(), files);
    assert.ok(!info.Config.Env.some(s => /^(http|https|all)_proxy=.+/i.test(s)));
    assert.ok(!info.Config.Env.some(s => /IRMINSUL|DATABASE_URL|PASSWORD|TOKEN/.test(s)));
  }
  const bindings = inspect(web).HostConfig.PortBindings;
  assert.deepEqual(Object.keys(bindings), ["8443/tcp"]);
  assert.equal(bindings["8443/tcp"][0].HostIp, "127.0.0.1");
  assert.equal(Object.keys(inspect(api).HostConfig.PortBindings ?? {}).length, 0);
  assert.equal(compose("ps", "--services", "--status", "running").split("\n").sort().join(" "), "portal portal-api");
  assert.ok(!Object.hasOwn(inspect(web).NetworkSettings.Networks, storage));
  for (const network of Object.keys(inspect(api).NetworkSettings.Networks)) assert.ok(inspect(network).Internal);
  return { web, api };
}

async function verifyDeployment() {
  await prepare();
  const original = deploy();
  assert.equal(Object.keys(inspect(database).HostConfig.PortBindings ?? {}).length, 0);
  await verifySite(a);
  let cookie = await login(original.api);
  const headers = await catalog(cookie, false);
  const save = await request("/portal/v1/favorites/report", headers, "PUT");
  assert.ok([200, 204].includes(save.status), "favorite mutation failed " + save.status);
  console.log("Portal-only HTTPS login, discovery and favorite passed without Studio.");
  let last = original;
  for (const tag of [b, a]) {
    env.PORTAL_VERSION = tag;
    const current = deploy("portal");
    assert.equal(current.api, original.api);
    assert.notEqual(current.web, last.web);
    await verifySite(tag);
    await catalog(cookie, true);
    last = current;
  }
  console.log("Web rollout and rollback kept the API, session and saved favorite.");
  for (const tag of [b, a]) {
    docker("rm", "-f", project + "-fixtures");
    env.PORTAL_API_VERSION = tag;
    const current = deploy("portal-api");
    assert.equal(current.web, last.web);
    assert.notEqual(current.api, last.api);
    await verifySite(a);
    assert.equal((await request("/portal/v1/me", { cookie })).status, 401);
    cookie = await login(current.api);
    await catalog(cookie, true);
    last = current;
  }
  console.log("API rollout and rollback kept the web and saved favorite. Old sessions were rejected.");
  assert.equal(sql("SELECT count(*) FROM irminsul.portal_favorites"), "1");
  assert.equal(sql("SELECT count(*) FROM irminsul.audit_events WHERE event_type='favorite_added'"), "1");
  // Fault injection affects only the disposable external database.
  sql("DROP POLICY active_portal_session ON irminsul.portal_favorites");
  assert.equal((await request("/portal/v1/me", { cookie })).status, 503);
  await eventually(() => assert.equal(inspect(last.api).State.Health.Status, "unhealthy"));
  console.log("Portal API readiness failed after loss of a required 00503 policy.");
}

try {
  await verifyDeployment();
} finally {
  clean("rm", "-f", project + "-fixtures");
  clean(...args, "down", "--timeout", "5");
  clean("rm", "-f", database);
  clean("network", "rm", storage);
  clean("image", "rm", ...[a, b].flatMap(tag => ["irminsul/portal:" + tag, "irminsul/api:" + tag]));
  rmSync(dir, { force: true, recursive: true });
}
