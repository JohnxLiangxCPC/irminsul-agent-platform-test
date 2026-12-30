import assert from "node:assert/strict";
import { randomBytes, randomUUID } from "node:crypto";
import http from "node:http";
import { resolve } from "node:path";
import { text } from "node:stream/consumers";

const card = (name, displayName, mode) => ({
  name, displayName, description: "將產品文件與郵件翻成指定語言，保留專有名詞。",
  defaultInputModes: [mode],
  supportedInterfaces: [{ protocolVersion: "1.0", protocolBinding: "JSONRPC", url: "https://hidden.invalid" }],
});
const agentId = "external-translate";
const body = { agentId, input: "private-marker\n<img src=x onerror=alert(1)>" };
const path = "/portal/v1/tasks";

export async function verifySubmission(browser, { portal, issuer, listen, deploy, login, direct }) {
  const token = randomBytes(32).toString("base64url");
  const tasks = new Map();
  const posts = [];
  const errors = [];
  const dropAck = Promise.withResolvers();
  let visible = true;
  let deny = false;
  // Deduplicate inside the gateway itself. The first call commits a task and
  // drops its HTTP connection before returning any acknowledgement.
  const gateway = http.createServer(async (req, res) => {
    res.setHeader("x-fixture-revision", "agent-tasks-v1");
    if (req.headers.authorization !== "Bearer " + token || req.headers.cookie || req.headers["x-csrf-token"]) {
      errors.push("wrong credential boundary");
      return res.writeHead(403).end();
    }
    res.setHeader("content-type", "application/json");
    if (req.method === "GET" && req.url === "/api/v1/agents") {
      const data = [card("image", "影像辨識", "image/png")];
      if (visible) data.push(card(agentId, "多語翻譯", "text/plain"));
      return res.end(JSON.stringify({ data }));
    }
    if (req.method !== "POST" || req.url !== "/api/v1/tasks") {
      errors.push("wrong operation");
      return res.writeHead(400).end();
    }
    const key = req.headers["idempotency-key"];
    const message = JSON.parse(await text(req));
    posts.push(key);
    if (!key || message.input?.messageId !== key || message.input.role !== "ROLE_USER" ||
        message.agent_id !== agentId || message.input.parts.length !== 1 ||
        typeof message.input.parts[0].text !== "string" ||
        Object.keys(message).sort().join() !== "agent_id,input" ||
        Object.keys(message.input).sort().join() !== "messageId,parts,role") {
      errors.push("invalid task projection");
      return res.writeHead(400).end();
    }
    if (deny) return res.writeHead(403).end('{"message":"hidden-gateway-error"}');
    if (!tasks.has(key)) tasks.set(key, { message, id: "platform-" + (tasks.size + 1) });
    const task = tasks.get(key);
    if (JSON.stringify(task.message) !== JSON.stringify(message)) return res.writeHead(409).end();
    if (posts.length === 1) {
      await dropAck.promise;
      return res.destroy();
    }
    await new Promise(done => setTimeout(done, 100));
    res.writeHead(202).end(JSON.stringify({
      schema_version: 1, org_id: "north", project_id: "review", agent_id: agentId,
      task_id: task.id, upstream_id: "upstream-secret", version: 1, state: "working",
    }));
  });
  const port = await listen(gateway);
  const start = () => deploy("review", { address: "127.0.0.1:" + port,
    grants: [{ tenant: "north", project: "review", subject: "00000000-0000-4000-8000-000000000019",
      token, submit: true, expiresAt: Math.floor(Date.now() / 1000) + 600 }] });
  const context = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: "block" });
  try {
    await start();
    const page = await context.newPage();
    page.setDefaultTimeout(10000);
    page.on("pageerror", () => errors.push("browser error"));
    await context.route("**/*", route => {
      const req = route.request();
      const url = new URL(req.url());
      if (![portal, issuer].includes(url.origin) || req.headers().authorization || /^\/(api|a2a|v1|mcp)\//.test(url.pathname)) {
        errors.push("unexpected browser destination");
        return route.abort();
      }
      return route.continue();
    });
    let headers = await login(page, "review");
    const button = name => page.getByRole("button", { name, exact: true });
    const show = name => page.getByText(name, { exact: true }).first().waitFor();
    const submit = button("提交任務");
    const area = page.getByRole("textbox", { name: "任務內容" });
    const post = (key, value, auth = headers) => direct(portal, path, {
      ...auth, "content-type": "application/json", "idempotency-key": key,
    }, JSON.stringify(value));

    await button("多語翻譯").click();
    await area.waitFor();
    assert.ok(await submit.isDisabled());
    await button("插入範例").click();
    assert.ok((await area.inputValue()).length > 0);
    await area.fill("字".repeat(1366));
    assert.ok(await submit.isDisabled());
    await area.fill("private-marker");
    await area.press("Enter");
    await area.evaluate(node => node.dispatchEvent(new KeyboardEvent("keydown", {
      key: "Enter", ctrlKey: true, isComposing: true, bubbles: true,
    })));
    assert.equal(await area.inputValue(), "private-marker\n");
    assert.equal(posts.length, 0);
    await area.fill(body.input);
    for (const width of [360, 768, 1280, 1440]) {
      await page.setViewportSize({ width, height: 900 });
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
      if (process.env.PORTAL_SCREENSHOTS) {
        await page.screenshot({ path: resolve(process.env.PORTAL_SCREENSHOTS, "composer-" + width + ".png"), fullPage: true });
      }
    }
    assert.equal(await page.locator("img").count(), 0);
    await submit.evaluate(btn => { btn.click(); btn.click(); });
    await button("正在提交…").waitFor();
    const first = page.waitForResponse(r => r.url() === portal + path);
    dropAck.resolve();
    const failed = await first;
    assert.equal(failed.status(), 503);
    const key = failed.request().headers()["idempotency-key"];
    assert.ok(key && posts.length === 1 && posts[0] === key);
    assert.equal(tasks.size, 1);
    assert.ok(tasks.get(key).message.input.parts[0].text === body.input);
    const retry = button("用原始內容重試");
    await retry.waitFor();
    assert.ok(!await area.isEditable());
    await page.evaluate(() => window.dispatchEvent(new Event("focus")));
    await button("返回代理目錄").click();
    await button("多語翻譯").click();
    await retry.waitFor();
    assert.equal(posts.length, 1);
    const second = page.waitForResponse(r => r.url() === portal + path);
    await retry.click();
    const accepted = await second;
    assert.equal(accepted.status(), 202);
    assert.equal(accepted.headers()["cache-control"], "no-store");
    const receipt = await accepted.json();
    assert.deepEqual(Object.keys(receipt), ["ref"]);
    assert.match(receipt.ref, /^[a-f0-9-]{36}$/);
    await show("已提交任務");
    await page.getByText("任務參考編號").click();
    await show(receipt.ref);
    assert.doesNotMatch(await page.content(), /platform-1|upstream-secret|private-marker|onerror/);
    assert.deepEqual(posts, [key, key]);
    assert.equal(tasks.size, 1);
    assert.equal((await post(key, { ...body, input: "changed" })).status, 409);
    assert.equal((await post(key, body, { ...headers, "x-csrf-token": "" })).status, 403);
    for (const value of [{ ...body, project: "other" }, { ...body, input: " " }, { ...body, input: "字".repeat(1366) }]) {
      assert.equal((await post(randomUUID(), value)).status, 400);
    }
    assert.equal((await post(randomUUID(), { ...body, agentId: "image" })).status, 422);
    visible = false;
    assert.equal((await post(key, body)).status, 404);
    visible = true;
    assert.equal(posts.length, 2);

    // A fresh API process has no session state. After reauthentication the
    // same owner recovers the exact reference without another upstream POST.
    await button("登出").click();
    await page.getByRole("link", { name: "使用 測試組織 登入" }).waitFor();
    await start();
    headers = await login(page, "review");
    const replay = await post(key, body);
    assert.equal(replay.status, 202);
    assert.deepEqual(JSON.parse(replay.body), receipt);
    assert.equal(posts.length, 2);
    const concurrent = randomUUID();
    const [a, b] = await Promise.all([post(concurrent, body), post(concurrent, body)]);
    assert.deepEqual([a.status, b.status], [202, 202]);
    assert.equal(a.body, b.body);
    assert.notEqual(a.body, replay.body);
    assert.equal(posts.length, 3);
    assert.equal(tasks.size, 2);
    deny = true;
    await button("多語翻譯").click();
    await area.fill("private-marker");
    await area.press("Control+Enter");
    await show("無法提交任務。你已失去權限，或代理目前無法使用。");
    assert.ok(await submit.isDisabled());
    assert.doesNotMatch(await page.content(), /hidden-gateway-error|platform-2/);
    assert.deepEqual(await page.evaluate(() => [localStorage.length, sessionStorage.length]), [0, 0]);
    assert.equal(posts.length, 4);
    assert.equal(tasks.size, 2);
    assert.deepEqual(errors, []);
    console.log("V19 verified double click, lost acknowledgement, stable receipt after restart, concurrent replay, conflict and denial");
  } finally {
    dropAck.resolve();
    await context.close();
    gateway.close();
  }
}
