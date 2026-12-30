import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { text } from "node:stream/consumers";

// Observe socket destinations independently of application logs. Never
// capture send/receive buffers, process arguments or the environment.
export function monitor(args, options, ports) {
  assert.equal(options.env.OTEL_TRACES_EXPORTER, "none");
  const dir = mkdtempSync(join(tmpdir(), "portal-egress-"));
  const calls = join(dir, "calls"), pid = join(dir, "pid");
  const child = spawn("strace", ["-ff", "-qq", "-e", "trace=socket,connect", "-o", calls,
    "/bin/sh", "-c", 'echo $$ > "$1"; shift; exec "$@"', "sh", pid, ...args], options);
  const ended = once(child, "exit");
  async function finish() {
    try {
      if (child.exitCode === null && !child.signalCode) {
        const api = Number(readFileSync(pid, "utf8"));
        assert.ok(Number.isInteger(api) && api > 1);
        process.kill(api, "SIGTERM");
      }
      assert.equal((await ended)[0], 0);
      const observed = new Set();
      const lines = readdirSync(dir).filter(file => file.startsWith("calls."))
        .flatMap(file => readFileSync(join(dir, file), "utf8").split("\n"));
      for (const line of lines) {
        if (line.includes("socket(")) assert.match(line, /socket\(AF_(INET|UNIX), SOCK_STREAM/);
        if (!line.includes("connect(")) continue;
        // glibc may query the machine's local name service cache.
        if (line.includes('{sa_family=AF_UNIX, sun_path="/var/run/nscd/socket"}')) continue;
        const dest = /connect\(\d+, \{sa_family=AF_INET, sin_port=htons\((\d+)\), sin_addr=inet_addr\("127\.0\.0\.1"\)/.exec(line);
        assert.ok(dest && ports.includes(Number(dest[1])), "unexpected API destination");
        observed.add(Number(dest[1]));
      }
      assert.equal(observed.size, 3, "expected only PostgreSQL, token endpoint and Agent Gateway");
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  }
  return { child, finish };
}

const subject = "00000000-0000-4000-8000-000000000023";
const card = { name: "review", displayName: "程式碼審閱", description: "fixture-private-card",
  defaultInputModes: ["text/plain"], supportedInterfaces: [
    { protocolVersion: "1.0", protocolBinding: "JSONRPC", url: "https://hidden.invalid" },
  ] };

export async function verifyEvidence(browser, { portal, issuer, listen, deploy, login, direct }) {
  const token = "fixture-private-grant-" + randomBytes(32).toString("hex");
  const errors = [];
  const receipts = new Map(), tasks = new Map();
  let cancellations = 0;
  const gateway = http.createServer(async (req, res) => {
    res.setHeader("x-fixture-revision", "agent-tasks-v1");
    res.setHeader("content-type", "application/json");
    if (req.headers.authorization !== "Bearer " + token || req.headers.cookie || req.headers["x-csrf-token"]) {
      errors.push("wrong gateway credentials");
      return res.writeHead(403).end();
    }
    const key = req.headers["idempotency-key"];
    if (req.method === "GET" && req.url === "/api/v1/agents") {
      return res.end(JSON.stringify({ data: [card] }));
    }
    if (req.method === "POST" && req.url === "/api/v1/tasks") {
      const message = JSON.parse(await text(req));
      if (!key || receipts.has(key) || message.agent_id !== card.name || message.input.messageId !== key ||
          message.input.parts[0].text !== "fixture-private-prompt") {
        errors.push("unexpected submission");
        return res.writeHead(400).end();
      }
      const id = "gateway-" + randomUUID();
      const job = { task_id: id, org_id: "north", project_id: "review", schema_version: 1,
        agent_id: card.name, version: 1, state: "working", upstream_id: "fixture-private-upstream" };
      receipts.set(key, id);
      tasks.set(id, job);
      return res.writeHead(202).end(JSON.stringify(job));
    }
    const match = /^\/api\/v1\/tasks\/([\w-]+)(\/cancel)?$/.exec(req.url);
    const job = tasks.get(match?.[1]);
    if (job && req.method === "GET" && !match[2]) return res.end(JSON.stringify(job));
    if (job && req.method === "POST" && match[2] && key && await text(req) === "{}") {
      cancellations++;
      res.end(JSON.stringify({ ...job, version: 2, state: "cancel_requested" }));
      Object.assign(job, { version: 3, state: "canceled" });
      return;
    }
    errors.push("unexpected gateway operation");
    res.writeHead(404).end();
  });
  const port = await listen(gateway);
  const context = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: "block" });
  try {
    await deploy("review", { address: "127.0.0.1:" + port, grants: [
      { tenant: "north", project: "review", subject, token, submit: true, manage: true,
        expiresAt: Math.floor(Date.now() / 1000) + 600 },
    ] });
    const page = await context.newPage();
    page.setDefaultTimeout(15000);
    page.on("pageerror", () => errors.push("browser error"));
    await context.route("**/*", route => {
      const req = route.request(), url = new URL(req.url());
      if ((url.origin === portal || (url.origin === issuer && url.pathname === "/authorize")) &&
          !req.headers().authorization) return route.continue();
      errors.push("unexpected browser destination");
      return route.abort();
    });
    const headers = await login(page, "review");
    const button = name => page.getByRole("button", { name, exact: true });
    const status = name => page.locator(".task-detail .status").filter({ hasText: name }).waitFor();
    const submit = async () => {
      await page.getByRole("textbox", { name: "任務內容" }).fill("fixture-private-prompt");
      const accepted = page.waitForResponse(r => r.request().method() === "POST" &&
        r.url() === portal + "/portal/v1/tasks");
      await button("提交任務").click();
      const reply = await accepted;
      assert.equal(reply.status(), 202);
      const { ref } = await reply.json();
      const platform = receipts.get(reply.request().headers()["idempotency-key"]);
      assert.ok(platform && ref && platform !== ref);
      await button("查看任務").click();
      await status("執行中");
      assert.equal(page.url(), portal + "/tasks/" + ref);
      return { ref, platform };
    };
    await button(card.displayName).click();
    const completed = await submit();
    Object.assign(tasks.get(completed.platform), { state: "completed", version: 2,
      answer: "fixture-private-answer", cost_pending: true });
    await status("已完成");
    await page.locator(".answer").getByText("fixture-private-answer").waitFor();
    await page.getByText("費用待結算").waitFor();
    await button("建立另一個任務").click();
    const canceled = await submit();
    await button("取消任務").click();
    await status("已取消");
    assert.equal(tasks.get(canceled.platform).state, "canceled");
    assert.ok(!/fixture-private-answer|gateway-[\da-f-]{36}/.test(await page.content()), "unexpected task data");

    const rejected = await direct(portal, "/portal/v1/tasks", {
      ...headers, "idempotency-key": randomUUID(), "content-type": "application/json",
    }, JSON.stringify({ agentId: card.name, input: "fixture-private-denial", tool: "unavailable" }));
    assert.equal(rejected.status, 400);
    await button("登出").click();
    await page.getByRole("link", { name: "使用 測試組織 登入" }).waitFor();
    assert.equal((await direct(portal, "/portal/v1/me", headers)).status, 401);
    assert.equal(receipts.size, 2);
    assert.equal(cancellations, 1);
    assert.deepEqual(errors, []);
    // Only the two independent receipt pairs go to the Rust assertion
    // process. They are compared in memory and never printed to CI.
    process.stdout.write(JSON.stringify([completed, canceled]));
  } finally {
    await context.close();
    gateway.close();
  }
}
