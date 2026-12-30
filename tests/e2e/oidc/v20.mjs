import assert from "node:assert/strict";
import { randomBytes, randomUUID } from "node:crypto";
import http from "node:http";
import { resolve } from "node:path";
import { text } from "node:stream/consumers";
import { setTimeout as wait } from "node:timers/promises";

const path = "/portal/v1/tasks";
const card = {
  name: "review", displayName: "程式碼審閱", description: "檢查程式碼並提出測試建議。",
  defaultInputModes: ["text/plain"],
  supportedInterfaces: [{ protocolVersion: "1.0", protocolBinding: "JSONRPC", url: "https://hidden.invalid" }],
};
const answer = "建議設定**重試上限**，並在 `retry` 加入等待時間。請參考[測試指南](https://example.invalid)。\n\n" +
  "以下為原始輸入範例\n<img src=x onerror=alert(1)>\n[private-answer](javascript:bad)";

export async function verifyTracking(browser, { portal, issuer, listen, deploy, login, direct }) {
  const token = randomBytes(32).toString("base64url");
  const tasks = new Map();
  const errors = [];
  const cancellations = [];
  let visible = true;
  let unavailable = false;
  let reads = 0;
  const gateway = http.createServer(async (req, res) => {
    res.setHeader("x-fixture-revision", "agent-tasks-v1");
    res.setHeader("content-type", "application/json");
    if (req.headers.authorization !== "Bearer " + token || req.headers.cookie || req.headers["x-csrf-token"]) {
      errors.push("wrong credential boundary");
      return res.writeHead(403).end();
    }
    if (req.method === "GET" && req.url === "/api/v1/agents") {
      return res.end(JSON.stringify({ data: visible ? [card] : [] }));
    }
    if (req.method === "POST" && req.url === "/api/v1/tasks") {
      const id = "platform-" + (tasks.size + 1);
      const task = { schema_version: 1, org_id: "north", project_id: "review", agent_id: "review",
        task_id: id, upstream_id: "upstream-secret", version: 1, state: "working" };
      tasks.set(id, task);
      return res.writeHead(202).end(JSON.stringify(task));
    }
    const match = /^\/api\/v1\/tasks\/(platform-\d+)(\/cancel)?$/.exec(req.url);
    const task = tasks.get(match?.[1]);
    if (task && req.method === "GET" && !match[2]) {
      reads++;
      if (unavailable) return res.writeHead(503).end();
      if (task.version === 1) res.setHeader("Retry-After", "3");
      return res.end(JSON.stringify({ ...task, internal_event: "hidden-detail" }));
    }
    if (task && req.method === "POST" && match[2] && req.headers["idempotency-key"] && await text(req) === "{}") {
      cancellations.push(req.headers["idempotency-key"]);
      Object.assign(task, { version: 2, state: "cancel_requested" });
      if (task.task_id === "platform-1") return res.destroy();
      // Completion wins before the next GET. The cancellation response
      // itself cannot publish a result or determine the final state.
      res.end(JSON.stringify(task));
      Object.assign(task, { version: 3, state: "completed", answer, cost_pending: true });
      return;
    }
    errors.push("wrong operation");
    res.writeHead(400).end();
  });
  const port = await listen(gateway);
  const context = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: "block" });
  try {
    await deploy("review", { address: "127.0.0.1:" + port,
      grants: [{ tenant: "north", project: "review", subject: "00000000-0000-4000-8000-000000000020",
        token, submit: true, manage: true, expiresAt: Math.floor(Date.now() / 1000) + 600 }] });
    const page = await context.newPage();
    page.setDefaultTimeout(12000);
    page.on("pageerror", () => errors.push("browser error"));
    await context.route("**/*", route => {
      const req = route.request();
      if (![portal, issuer].includes(new URL(req.url()).origin) || req.headers().authorization) {
        errors.push("unexpected browser destination");
        return route.abort();
      }
      return route.continue();
    });
    const headers = await login(page, "review");
    const button = name => page.getByRole("button", { name, exact: true });
    const status = name => page.locator(".task-detail .status").filter({ hasText: name }).waitFor();
    const post = async () => {
      const response = await direct(portal, path, {
        ...headers, "content-type": "application/json", "idempotency-key": randomUUID(),
      }, JSON.stringify({ agentId: "review", input: "檢查重試次數" }));
      assert.equal(response.status, 202);
      return JSON.parse(response.body).ref;
    };
    const visibility = hidden => page.evaluate(value => {
      if (value) Object.defineProperty(document, "hidden", { configurable: true, value });
      else delete document.hidden;
      document.dispatchEvent(new Event("visibilitychange"));
    }, hidden);

    await button("程式碼審閱").click();
    await page.getByRole("textbox", { name: "任務內容" }).fill("檢查重試次數");
    await button("提交任務").click();
    await button("查看任務").click();
    await status("執行中");
    const first = page.url().split("/").at(-1);
    await button("返回我的任務").click();
    await page.locator(".task-list button").click();
    await status("執行中");
    assert.equal(page.url(), portal + "/tasks/" + first);
    await visibility(true);
    await page.locator(".task-columns").waitFor({ state: "detached" });
    const paused = reads;
    await wait(3300);
    assert.equal(reads, paused);
    const response = () => page.waitForResponse(r => r.url() === portal + path + "/" + first);
    const resumed = response();
    await visibility(false);
    const reply = await resumed;
    assert.equal(reply.headers()["retry-after"], "3");
    const start = Date.now();
    const poll = await response();
    assert.ok(Date.now() - start >= 2800);
    assert.equal(poll.request().headers()["x-portal-poll"], "1");
    assert.equal(tasks.size, 1);
    const cancel = button("取消任務");
    const lost = page.waitForResponse(r => r.url().endsWith("/cancel"));
    await cancel.evaluate(node => { node.click(); node.click(); });
    const receipt = await lost;
    assert.equal(receipt.status(), 202);
    const key = receipt.request().headers()["idempotency-key"];
    await status("已請求取消");
    assert.equal(await cancel.count(), 0);
    const retry = await direct(portal, path + "/" + first + "/cancel", { ...headers, "idempotency-key": key }, "");
    assert.equal(retry.status, 202);
    assert.deepEqual(cancellations, [key]);
    Object.assign(tasks.get("platform-1"), { state: "canceled", version: 3 });
    await status("已取消");
    const stopped = reads;
    await wait(3900);
    assert.equal(reads, stopped);

    const second = await post();
    await page.goto(portal + "/tasks/" + second);
    await status("執行中");
    unavailable = true;
    await button("重新整理").click();
    await page.getByText(/正在重新連線/).waitFor();
    unavailable = false;
    await button("重新檢查").click();
    await status("執行中");
    await cancel.click();
    await status("已完成");
    await button("建立另一個任務").waitFor();
    assert.equal(cancellations.length, 2);
    assert.equal(tasks.size, 2);
    assert.equal(await cancel.count(), 0);
    await page.getByText("費用待結算").waitFor();
    assert.equal(await page.locator(".answer strong").textContent(), "重試上限");
    assert.equal(await page.locator(".answer a").getAttribute("href"), "https://example.invalid/");
    assert.match(await page.locator(".answer a").getAttribute("rel"), /noreferrer/);
    assert.equal(await page.locator(".answer img").count(), 0);
    assert.match(await page.locator(".answer").textContent(), /onerror.*\n.*javascript:bad/);
    assert.equal(await page.locator(".task-columns li").count(), 4);
    assert.doesNotMatch(await page.content(), /platform-\d|hidden-detail|upstream-secret/);
    assert.equal(await page.locator("details code").isVisible(), false);
    for (const width of [360, 768, 1280, 1440]) {
      await page.setViewportSize({ width, height: 900 });
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
      if (process.env.PORTAL_SCREENSHOTS) {
        await page.screenshot({ path: resolve(process.env.PORTAL_SCREENSHOTS, "task-" + width + ".png"), fullPage: true });
      }
    }
    const detail = await direct(portal, path + "/" + second, headers);
    assert.equal(detail.headers["cache-control"], "no-store");
    assert.deepEqual(JSON.parse(detail.body).activity.map(item => Object.keys(item).sort()),
      Array.from({ length: 4 }, () => ["at", "status"]));
    visible = false;
    await page.evaluate(() => window.dispatchEvent(new Event("focus")));
    await page.getByText(/無法存取這項任務/).waitFor();
    assert.doesNotMatch(await page.content(), /private-answer/);
    visible = true;
    for (let n = 3; n <= 7; n++) {
      await post();
      Object.assign(tasks.get("platform-" + n), { state: "failed", version: 2 });
    }
    await button("返回我的任務").click();
    await button("下一頁").click();
    await page.getByText("第 2 頁").waitFor();
    assert.equal(await page.locator(".task-list button").count(), 1);
    const history = await direct(portal, path, headers);
    assert.doesNotMatch(history.body, /private-answer|platform-|hidden-detail|upstream-secret/);
    const { nextCursor } = JSON.parse(history.body);
    assert.ok(nextCursor);
    assert.equal((await direct(portal, path + "?status=canceled&cursor=" + nextCursor, headers)).status, 400);
    const filtered = page.waitForResponse(r => r.url().includes("status=canceled") && r.status() === 200);
    await page.getByRole("combobox").selectOption("canceled");
    await filtered;
    await page.getByText("第 2 頁").waitFor({ state: "detached" });
    await page.locator(".task-list button").click();
    await status("已取消");
    assert.equal(page.url(), portal + "/tasks/" + first);
    assert.equal(tasks.size, 7);
    assert.equal(cancellations.length, 2);
    assert.deepEqual(errors, []);
    console.log("V20 verified reopen, pause, retry hint, lost cancel reply, reconciliation, completion race, redaction and paging");
  } finally {
    await context.close();
    gateway.close();
  }
}
