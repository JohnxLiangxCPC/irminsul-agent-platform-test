import assert from "node:assert/strict";
import { verifyBindings } from "./bindings.mjs";
import { existsSync } from "node:fs";
import { text } from "node:stream/consumers";
import { chromium } from "playwright-core";

const [, , origin] = process.argv;
assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/);
const executablePath = ["/usr/bin/google-chrome", "/usr/bin/chromium"].find(existsSync);
assert.ok(executablePath, "Install Chrome or Chromium");
const browser = await chromium.launch({ executablePath });
const context = await browser.newContext({ viewport: { width: 1360, height: 940 }, serviceWorkers: "block" });
const page = await context.newPage();
page.setDefaultTimeout(8000);
const failures = [];
const requests = [];
const releases = process.argv[3] === "release";
page.on("pageerror", error => failures.push(error.message));
await context.route("**/*", async route => {
  const req = route.request();
  const url = new URL(req.url());
  if (url.origin !== origin || /^\/(api\/v1\/tasks|a2a|v1|mcp|admin)\b/.test(url.pathname) ||
      (!releases && /\/(releases|release-review)\b/.test(url.pathname) &&
        !(url.pathname === "/api/v1/releases" && req.method() === "GET"))) {
    failures.push("unexpected destination");
    return route.abort();
  }
  if (url.pathname.startsWith("/api/")) {
    if (req.method() !== "GET" && req.headers()["x-csrf-token"] !== "fixture-only") {
      failures.push("missing Studio mutation protection");
    }
    requests.push({ path: url.pathname, method: req.method(), headers: req.headers(), body: req.postData() });
  }
  return route.continue();
});
const button = name => page.getByRole("button", { name, exact: true });
const shown = label => page.getByText(label, { exact: true }).filter({ visible: true }).first().waitFor();
const shot = async name => {
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  if (process.env.STUDIO_SCREENSHOTS) {
    await page.screenshot({ path: process.env.STUDIO_SCREENSHOTS + "/" + name + ".png", fullPage: true });
  }
};

async function verifyEditing() {
  const start = requests.length;
  await page.setViewportSize({ width: 1360, height: 940 });
  await page.goto(origin);
  await shown("代理設定");
  await shot("builder");
  await page.getByText("Connections", { exact: true }).first().click();
  await shown("未驗證");
  await shown("相容");
  await shown("alice");
  await shot("connections");
  await button("重新檢查").click();
  await page.getByText("開啟 Builder").click();
  await page.setViewportSize({ width: 375, height: 812 });
  await shown("代理設定");
  await shot("mobile");
  await page.getByLabel("代理名稱").fill("browser-review");
  await page.getByLabel("模型別名").selectOption("review-fast");
  const tool = page.getByRole("checkbox", { name: /github__read_pr/ });
  await tool.uncheck();
  await shown("已選取 0 項");
  await tool.check();
  await page.getByLabel("模型呼叫次數").fill("4");
  assert.ok(await button("儲存草稿").isDisabled());
  await page.getByLabel("模型呼叫次數").fill("3");
  await button("儲存草稿").click();
  await shown("已儲存 · r1");
  const created = requests.slice(start).filter(r => r.path === "/api/v1/agents");
  assert.equal(created.length, 1);
  assert.equal(created[0].method, "POST");
  const draft = JSON.parse(created[0].body);
  assert.deepEqual(draft.spec.memory, { mode: "task" });
  assert.deepEqual(draft.spec.tools, [{ name: "github__read_pr", namespace: "engineering", effect: "read" }]);
  assert.ok(!created[0].body.includes("sandbox"));
  assert.ok(!requests.slice(start).some(r => r.path.endsWith("/tasks")));
  await page.getByLabel("代理指令").fill("Summarize the PR.");
  await button("儲存草稿").click();
  await shown("已儲存 · r2");
  assert.equal(requests.find(r => r.method === "PATCH").headers["if-match"], '"1"');
  await button("凍結版本").click();
  await page.getByText(/sha256:5c719e/).waitFor();
  await button("確認凍結").click();
  await shown("v1");
  await page.reload();
  await shown("v1");
  assert.equal(await page.getByLabel("代理指令").inputValue(), "Summarize the PR.");
  await page.getByLabel("代理指令").fill("Review the PR.");
  await button("版本差異").click();
  assert.equal(await page.locator("del").innerText(), "Summarize the PR.");
  assert.equal(await page.locator("ins").innerText(), "Review the PR.");
  await button("關閉").click();

  // A concurrent edit must leave the local unsaved changes intact.
  const peer = await context.newPage();
  await peer.goto(page.url());
  await peer.getByLabel("代理指令").fill("Check the PR.");
  await peer.getByRole("button", { name: "儲存草稿" }).click();
  await peer.getByText("已儲存 · r3").waitFor();
  await peer.getByRole("button", { name: "凍結版本" }).click();
  await peer.getByRole("button", { name: "確認凍結" }).click();
  await peer.getByText("v2", { exact: true }).waitFor();
  await peer.close();
  await button("儲存草稿").click();
  await page.getByText(/草稿已由其他人更新/).waitFor();
  assert.equal(await page.getByLabel("代理指令").inputValue(), "Review the PR.");

  // The author may navigate to Releases but cannot see publisher records.
  await page.getByRole("link", { name: "Releases" }).click();
  await shown("無法讀取發布紀錄");
  assert.equal(await button("核准並排入佇列").count(), 0);
  await page.goBack();
  await shown("代理設定");
  assert.equal(await page.getByLabel("代理指令").inputValue(), "Review the PR.");

  // Approval of PR Summarizer must not extend to this second agent.
  await page.getByRole("link", { name: "在 Playground 開啟" }).click();
  await button("執行任務").click();
  await page.getByText(/找不到可用的任務或預覽/).waitFor();
  assert.ok(!requests.slice(start).some(r => r.path.endsWith("/tasks")));
}

async function verifyDraftDeletion() {
  await page.getByRole("link", { name: "Agent Builder" }).click();
  const draftUrl = page.url();
  const path = "/api/v1/agents/" + new URL(draftUrl).searchParams.get("draft");
  const deletes = () => requests.filter(r => r.path === path && r.method === "DELETE");
  const dialog = page.getByRole("dialog", { name: "刪除此草稿？" });
  const open = () => button("刪除草稿").click();
  const confirm = () => button("確認刪除").click();

  // The peer saved r3 while this author still has r2 and an unsaved edit.
  await open();
  await dialog.getByText(/browser-review.*r2/).waitFor();
  await dialog.getByText(/尚未儲存的修改/).waitFor();
  await shot("delete-draft-mobile");
  await button("取消").click();
  assert.equal(deletes().length, 0);
  await open();
  await confirm();
  await dialog.getByRole("alert").filter({ hasText: "草稿已由其他人更新" }).waitFor();
  await button("返回編輯").click();
  assert.equal(await page.getByLabel("代理指令").inputValue(), "Review the PR.");
  assert.equal(deletes()[0].headers["if-match"], '"2"');

  await page.reload();
  await shown("已儲存 · r3");
  assert.equal(await page.getByLabel("代理指令").inputValue(), "Check the PR.");
  const version = await page.getByRole("link", { name: "在 Playground 開啟" }).getAttribute("href");
  assert.equal(await page.getByRole("link", { name: "審核私有版本" }).getAttribute("href"),
    version.replace("#playground/", "#releases/private/"));
  await open();
  await dialog.getByText(/browser-review.*r3/).waitFor();
  const offline = route => route.abort("connectionreset");
  await page.route(origin + path, offline);
  await confirm();
  await dialog.getByText(/無法確認刪除結果/).waitFor();
  assert.equal(await button("確認刪除").count(), 0);
  await button("返回編輯").click();
  assert.equal(await page.getByLabel("代理指令").inputValue(), "Check the PR.");
  await page.unroute(origin + path, offline);
  await page.reload();
  await shown("已儲存 · r3");
  await open();
  await confirm();
  await shown("已刪除草稿");
  assert.equal(deletes().length, 2);
  assert.equal(deletes()[1].headers["if-match"], '"3"');
  assert.ok(!new URL(page.url()).searchParams.has("draft"));
  assert.equal(await page.getByLabel("代理指令").count(), 0);
  const frozen = page.getByRole("link", { name: "在 Playground 開啟凍結版本" });
  assert.equal(await frozen.getAttribute("href"), version);
  await frozen.click();
  await page.locator(".pinned").getByText(/sha256:/).waitFor();
  await page.getByRole("link", { name: "Agent Builder" }).click();
  await button("建立新草稿").click();
  await shown("新草稿");
  assert.equal(await button("刪除草稿").count(), 0);
  await page.goto(draftUrl);
  await shown("找不到這份草稿或版本。");
  assert.equal(deletes().length, 2);
}

async function verifyHistory(sampleId) {
  const deleted = new URL(page.url()).searchParams.get("draft");
  const start = requests.length;
  const lookup = page.getByRole("dialog", { name: "Agent 變更紀錄" });
  const query = lookup.getByLabel("Agent ID");
  const search = async id => {
    await query.fill(id);
    await button("查詢").click();
  };
  await button("開啟與歷史").click();
  await shown("草稿已刪除");
  assert.equal(await query.inputValue(), deleted);
  assert.equal(await button("開啟草稿").count(), 0);
  const events = lookup.getByRole("listitem");
  assert.equal(await events.count(), 6);
  assert.match(await events.first().innerText(), /刪除草稿\s*r4\s*alice/);
  assert.match(await events.nth(2).innerText(), /更新草稿\s*r3[\s\S]*代理指令/);
  assert.doesNotMatch(await lookup.innerText(), /Check the PR|Summarize the PR/);
  const inspect = button("檢視版本");
  assert.equal(await inspect.count(), 2);
  // A response for a different Agent must never become a preview link.
  const pin = "**/api/v1/versions/*";
  await page.route(pin, async route => {
    const response = await route.fetch();
    await route.fulfill({ response, json: { ...await response.json(), agent_id: sampleId } });
  });
  await inspect.last().click();
  await lookup.getByRole("alert").waitFor();
  assert.equal(await lookup.getByRole("link").count(), 0);
  await page.unroute(pin);
  await inspect.last().click();
  const old = lookup.getByRole("link", { name: "在 Playground 開啟 v1" });
  await old.waitFor();
  const destination = await old.getAttribute("href");
  await lookup.getByText("凍結的代理指令、工具與公開能力").click();
  await lookup.getByText("Summarize the PR.", { exact: true }).waitFor();
  await lookup.getByText("engineering/github__read_pr", { exact: true }).waitFor();
  await lookup.getByText("公開能力 · summarize-pull-request").waitFor();
  await shot("history-mobile");
  await old.click();
  await page.waitForURL(url => url.hash === destination);
  await page.locator(".pinned").getByText("browser-review").waitFor();
  await shown("v1");
  assert.ok(requests.slice(start).every(r => r.method === "GET"));

  await page.setViewportSize({ width: 1360, height: 940 });
  await page.goto(origin + "/#builder");
  const instructions = page.getByLabel("代理指令");
  await instructions.fill("Draft in progress.");
  await button("開啟與歷史").click();
  await query.fill("../bad");
  assert.ok(await button("查詢").isDisabled());
  await search("00000000-0000-0000-0000-000000000000");
  await shown("查無可讀取的變更紀錄。");
  await search(sampleId.toUpperCase());
  await shown("目前草稿 · r1");
  await shot("history");
  await button("開啟草稿").click();
  await button("取消").click();
  await button("關閉紀錄").click();
  assert.equal(await instructions.inputValue(), "Draft in progress.");
  const draftPath = origin + "/api/v1/agents/" + sampleId;
  await page.route(draftPath, route => route.fulfill({ status: 403, body: "" }));
  await button("開啟與歷史").click();
  await search(sampleId);
  await button("開啟草稿").click();
  await button("捨棄修改並開啟").click();
  await shown("無法存取，請確認登入狀態與專案權限。");
  assert.equal(await instructions.inputValue(), "Draft in progress.");
  assert.equal(new URL(page.url()).search, "");
  await page.unroute(draftPath);
  await button("開啟草稿").click();
  await button("捨棄修改並開啟").click();
  await shown("已儲存 · r1");
  assert.equal(new URL(page.url()).searchParams.get("draft"), sampleId);
  assert.equal(await page.locator(".agent-id code").textContent(), sampleId);
  assert.equal(await page.getByLabel("代理名稱").inputValue(), "pr-summarizer");
  await shown("v1");
  assert.ok(!requests.slice(start).some(r => r.method !== "GET" && !r.path.endsWith("/test")));
}

async function verifyStudio() {
  assert.deepEqual(await context.storageState(), { cookies: [], origins: [] });
  await page.goto(origin);
  await shown("新草稿");
  assert.equal(await page.getByLabel("代理名稱").inputValue(), "pr-summarizer");
  await page.getByLabel("模型別名").selectOption("review-fast");
  const read = page.getByRole("checkbox", { name: /github__read_pr/ });
  await read.uncheck();
  await shown("已選取 0 項");
  await read.check();
  await button("儲存草稿").click();
  await shown("已儲存 · r1");
  const created = requests.filter(r => r.path === "/api/v1/agents");
  assert.equal(created.length, 1);
  const sampleId = new URL(page.url()).searchParams.get("draft");
  const sample = JSON.parse(created[0].body);
  assert.equal(sample.metadata.name, "pr-summarizer");
  assert.equal(sample.spec.model.alias, "review-fast");
  assert.deepEqual(sample.spec.tools, [{ namespace: "engineering", name: "github__read_pr", effect: "read" }]);
  assert.deepEqual(sample.spec.memory, { mode: "task" });
  await button("凍結版本").click();
  await button("確認凍結").click();
  await shown("v1");
  await shot("frozen");
  const digest = await page.locator(".version code").innerText();
  assert.match(digest, /^sha256:[a-f0-9]{64}$/);
  await page.getByRole("link", { name: "審核私有版本" }).click();
  await button("核對版本").click();
  await shown("請確認發布者角色、沙盒連線權限與核准期限。");
  assert.equal(await button("核准此版本").count(), 0);
  await page.goBack();
  await shown("v1");
  await page.getByRole("link", { name: "在 Playground 開啟" }).click();
  await page.waitForURL(url => url.hash.startsWith("#playground/"));
  const versionId = new URL(page.url()).hash.split("/")[1];
  assert.match(versionId, /^[a-f0-9-]{36}$/);
  await page.locator(".pinned").getByText(digest, { exact: true }).waitFor();
  await page.getByLabel("任務內容").fill("Summarize PR 123.");
  await shot("playground");
  await button("執行任務").click();
  await page.getByText(/找不到可用的任務或預覽/).waitFor();
  assert.ok(!requests.some(r => r.path.endsWith("/tasks")));

  // Only the test operator sees this pipe. The browser stays on the same
  // Playground page while the publisher checks and rolls out its frozen pin.
  process.stdout.write(JSON.stringify([versionId, digest]) + "\n");
  assert.equal(await text(process.stdin), "ready");
  const [opened] = await Promise.all([
    page.waitForResponse(r => r.url() === origin + "/api/v1/versions/" + versionId + "/previews"),
    button("執行任務").click(),
  ]);
  assert.equal(opened.status(), 202);
  const preview = await opened.json();
  assert.equal(preview.versionId, versionId);
  assert.equal(preview.definitionDigest, digest);
  await page.getByText(/src\/retry.rs.*five to three/).waitFor();
  await shown("費用待結算");
  await shown("已允許唯讀 · 已完成");
  assert.equal(await page.locator(".timeline li").count(), 3);
  await shot("answer");
  const first = requests.filter(r => r.path.endsWith("/tasks"));
  assert.equal(first.length, 1);
  assert.equal(first[0].path, "/api/v1/previews/" + preview.previewId + "/tasks");
  assert.deepEqual(JSON.parse(first[0].body), { input: "Summarize PR 123." });
  await page.getByRole("link", { name: "查看 Runs" }).click();
  await shown("task-1");
  await shown(versionId);
  await shown(digest);
  await page.locator("summary").filter({ hasText: "github__read_pr" }).click();
  await page.locator("details[open]").getByText(/Operation ID/).waitFor();
  await shot("runs");
  await page.reload();
  await page.getByText(/src\/retry.rs/).waitFor();
  await page.getByLabel("平台任務 ID 或 Run ID").fill("task-1");
  await button("查詢").click();
  await page.waitForURL(url => url.hash === "#runs/task-1");
  await page.getByText(/src\/retry.rs/).waitFor();
  await page.setViewportSize({ width: 375, height: 812 });
  await shot("runs-mobile");

  await page.getByRole("link", { name: "Playground", exact: true }).click();
  await page.getByLabel("版本 ID", { exact: true }).fill(versionId);
  await button("載入版本").click();
  await button("執行任務").click();
  await shown("未授權工具已拒絕");
  assert.equal(await page.getByText(/src\/retry.rs/).count(), 0);
  await shot("refusal");
  await page.getByRole("link", { name: "新增任務" }).click();
  await button("執行任務").click();
  await shown("排隊中");
  await button("取消任務").click();
  await shown("已取消");
  assert.equal(await button("取消任務").count(), 0);
  assert.equal(requests.filter(r => r.path.endsWith("/cancel")).length, 1);
  assert.equal(requests.filter(r => r.path.endsWith("/tasks")).length, 3);
  await shot("cancelled");

  await verifyEditing();
  await verifyDraftDeletion();
  await verifyHistory(sampleId);
  for (const request of requests) {
    assert.ok(!request.headers.authorization);
    if (request.method === "POST" && !request.path.endsWith("/test")) {
      assert.match(request.headers["idempotency-key"], /^[a-f0-9-]{36}$/);
    }
  }

  const probe = "**/api/v1/connections/test";
  for (const pageName of ["connections", "builder"]) {
    for (const [status, title] of [[404, "沒有可用資源"], [403, "沒有存取權限"], [502, "連線不相容"], [503, "無法連線"]]) {
      const gate = Promise.withResolvers();
      await page.route(probe, async route => {
        await gate.promise;
        await route.fulfill({ status, body: "" });
      });
      await page.goto(origin + "/?state=" + status + "#" + pageName);
      await shown("正在檢查連線");
      gate.resolve();
      await shown(title);
      assert.equal(await button("儲存草稿").count(), 0);
      if (status === 404 && pageName === "builder") {
        await button("查詢變更紀錄").click();
        await page.getByLabel("Agent ID").fill(sampleId);
        await button("查詢").click();
        await shown("目前草稿 · r1");
        assert.equal(await button("開啟草稿").count(), 0);
        await button("檢視版本").click();
        await shown("pr-summarizer · v1");
        assert.equal(await page.getByRole("dialog").getByRole("link").count(), 0);
        await button("關閉紀錄").click();
      }
      await page.unroute(probe);
    }
  }
  await button("重新檢查").click();
  await shown("代理設定");
  // A valid report can also indicate an incompatible capability.
  await page.route(probe, async route => {
    const response = await route.fetch();
    await route.fulfill({ response, json: { ...await response.json(), toolCalling: "blocked" } });
  });
  await page.goto(origin + "/#connections");
  await button("重新檢查").click();
  await shown("已阻擋");
  await shot("blocked");
  await page.getByText("開啟 Builder").click();
  await shown("連線不相容");
  await page.unroute(probe);
  await page.route("**/api/v1/catalog/models", route => route.fulfill({ json: [] }));
  await button("重新檢查").click();
  await shown("沒有可用資源");
  assert.deepEqual(failures, []);
  console.error("Connections, Builder, Playground, Runs, cancellation, tool refusal and routing passed");
}

async function verifySessions(version) {
  await page.goto(origin);
  const enable = page.getByRole("checkbox", { name: "允許工作階段記憶" });
  await enable.waitFor();
  assert.equal(await enable.isChecked(), false);
  await enable.check();
  await page.getByText(/每次開啟 Playground/).waitFor();
  await page.goto(origin + "/#playground/" + version);
  await shown("單次任務記憶");
  await button("啟用工作階段記憶").click();
  await button("改用單次任務").waitFor();
  await button("執行任務").click();
  await page.getByText(/src\/retry.rs.*five to three/).waitFor();
  await page.getByRole("link", { name: "新增任務" }).click();
  await page.getByLabel("任務內容").fill("What was the previous retry limit?");
  await button("執行任務").click();
  await shown("five");
  const submitted = requests.filter(r => r.path.endsWith("/tasks")).map(r => JSON.parse(r.body));
  assert.equal(submitted.length, 2);
  assert.equal(submitted[0].session.generation, 1);
  assert.deepEqual(submitted[0].session, submitted[1].session);
  assert.deepEqual(Object.keys(submitted[1]).sort(), ["input", "session"]);
  await page.getByRole("link", { name: "查看 Runs" }).click();
  await shown("記憶與隱私");
  const { sessionId } = submitted[0].session;
  const path = "/api/v1/sessions/" + sessionId;
  const form = page.getByRole("form", { name: "清理收據" });
  const sessionInput = form.getByLabel("工作階段 ID");
  const receiptInput = form.getByLabel("收據 ID");
  const query = button("查詢收據");
  const matches = async (data, generation) => {
    await form.getByText(new RegExp("第 " + generation + " 代記憶 ·")).waitFor();
    assert.equal(await sessionInput.inputValue(), sessionId);
    assert.equal(await receiptInput.inputValue(), data.receipt);
    assert.equal(data.generation, generation + 1);
    assert.ok(!page.url().includes(data.receipt));
    assert.ok(!page.url().includes(sessionId));
  };
  const change = async reset => {
    const method = reset ? "POST" : "DELETE";
    const response = page.waitForResponse(r => r.request().method() === method &&
      r.url() === origin + path + (reset ? "/reset" : ""));
    await button(reset ? "重設記憶" : "刪除工作階段").click();
    const result = await response;
    assert.equal(result.status(), 202);
    return result.json();
  };

  page.on("dialog", dialog => dialog.accept());
  const first = await change(true);
  await shown("工作階段 · 第 2 代");
  await matches(first, 1);
  await shown("本頁收到的收據（1）");
  assert.equal(new URL(page.url()).hash, "#runs");
  assert.equal(await page.locator(".response").count(), 0);
  const second = await change(false);
  await shown("已停用");
  await matches(second, 2);
  assert.notEqual(first.receipt, second.receipt);
  await page.getByText("本頁收到的收據（2）").click();
  const lookup = path + "/deletions/" + first.receipt;
  const earlier = button("第 1 代 · " + first.receipt);
  await page.route(origin + lookup, route => route.fulfill({ json: { ...first, generation: second.generation } }));
  await earlier.click();
  await form.getByText(/無法核對清理收據/).waitFor();
  await page.unroute(origin + lookup);
  await earlier.click();
  await matches(first, 1);
  await shot("session-receipts");

  await page.reload();
  await shown("已停用");
  assert.equal(await receiptInput.inputValue(), "");
  assert.equal(await page.getByText(/本頁收到的收據/).count(), 0);
  const row = page.locator(".privacy article");
  for (let attempt = 0; attempt < 12 && !await row.getByText(/· 已清除/).count(); attempt++) {
    await button("更新清理進度").click();
    await page.waitForTimeout(150);
  }
  await row.getByText(/· 已清除/).waitFor();
  await row.getByText(second.receipt, { exact: true }).waitFor();
  await row.getByText(sessionId, { exact: true }).waitFor();
  await button("查詢此收據").click();
  await matches(second, 2);
  await shown("第 2 代記憶 · 已清除");

  await page.setViewportSize({ width: 375, height: 812 });
  await receiptInput.fill("../bad");
  assert.ok(await query.isDisabled());
  assert.equal(await form.getByRole("status").count(), 0);
  await receiptInput.fill(first.receipt.toUpperCase());
  await sessionInput.fill(sessionId.toUpperCase());
  await query.click();
  await matches(first, 1);
  await shown("第 1 代記憶 · 已清除");
  await shot("session-receipt-mobile");
  assert.equal(requests.filter(r => r.path === lookup && r.method === "GET").length, 2);
  assert.ok(requests.some(r => r.path === path + "/deletions/" + second.receipt));

  // The requested receipt remains accessible when the session falls out of the recent list.
  await page.route(origin + "/api/v1/sessions", route => route.fulfill({ json: [] }));
  await page.route(origin + lookup, route => route.fulfill({ json: { ...first, erased: false } }));
  await button("更新清理進度").click();
  await shown("目前沒有工作階段。");
  await shown("第 1 代記憶 · 等待清理");
  await page.unroute(origin + lookup);
  await page.unroute(origin + "/api/v1/sessions");
  await query.click();
  await shown("第 1 代記憶 · 已清除");

  // A receipt for another session, a substituted receipt or a denial must clear the old result.
  for (const override of [{ sessionId: version }, { receipt: second.receipt }, { erased: "yes" }]) {
    await page.route(origin + lookup, route => route.fulfill({ json: { ...first, erased: true, ...override } }));
    await query.click();
    await form.getByText(/無法核對清理收據/).waitFor();
    assert.equal(await form.getByRole("status").count(), 0);
    await page.unroute(origin + lookup);
  }
  await page.route(origin + lookup, route => route.fulfill({ status: 403, body: "" }));
  await query.click();
  await form.getByText(/無法存取/).waitFor();
  await page.unroute(origin + lookup);
  await sessionInput.fill(version);
  await query.click();
  await form.getByText(/找不到相符的工作階段或收據/).waitFor();
  assert.equal(await form.getByRole("status").count(), 0);
  assert.equal(requests.filter(r => r.method === "DELETE").length, 1);
  assert.equal(requests.filter(r => r.path.endsWith("/reset")).length, 1);
  assert.deepEqual(await context.storageState(), { cookies: [], origins: [] });
  assert.deepEqual(failures, []);
  console.error("Session opt-in, follow-up, reset, deletion and cleanup passed");
}

async function verifyEvaluation(mode) {
  const panel = page.getByRole("region", { name: "PR 評測與稽核" });
  const rows = panel.locator("tbody tr");
  assert.equal(await rows.count(), 4);
  assert.equal(await panel.getByRole("alert").count(), Number(mode !== "ready"));
  assert.equal(await panel.getByText("完整", { exact: true }).count(), mode === "missing" ? 0 : mode === "gap" ? 3 : 4);
  if (mode === "missing") {
    await shown("0 / 4 評測通過");
    assert.equal(await panel.getByText("缺少評測", { exact: true }).count(), 4);
  } else if (mode === "ready") {
    await shown("4 / 4 評測通過");
    await rows.first().getByText("2,445").waitFor();
  } else {
    await shown("3 / 4 評測通過");
    await rows.first().getByText("4,749").waitFor();
    await rows.first().getByText("步驟 3 · 成本超額").waitFor();
    if (mode === "gap") {
      await rows.filter({ hasText: "讀取逾時" }).getByText("步驟 2 · 缺少傳送紀錄").waitFor();
      await panel.getByRole("alert").getByText(/1 案稽核不完整/).waitFor();
    }
  }
  assert.doesNotMatch(await page.locator("body").innerText(), /evaluation\.|agent-runtime|github__read_pr|src\/retry.rs/);
  await page.setViewportSize({ width: 375, height: 812 });
  await shot("evaluation-mobile-" + mode);
}

async function lostReply(path, submit, body, status) {
  let first;
  await page.route(origin + path, async route => {
    const request = route.request();
    const response = await route.fetch();
    first = { status: response.status(), data: await response.json(), key: request.headers()["idempotency-key"],
      body: request.postData(), csrf: request.headers()["x-csrf-token"] };
    await route.abort();
  }, { times: 1 });
  await submit.click();
  await shown("未確認收據。請留在此頁，以原請求重試。");
  assert.equal(first.status, status);
  assert.equal(first.csrf, "fixture-only");
  assert.deepEqual(JSON.parse(first.body), body);
  assert.match(first.key, /^[a-f0-9-]{36}$/);
  const [response] = await Promise.all([
    page.waitForResponse(r => r.url() === origin + path), button("以原請求重試").click(),
  ]);
  assert.equal(response.status(), status);
  assert.equal(response.request().headers()["idempotency-key"], first.key);
  assert.equal(response.request().postData(), first.body);
  assert.deepEqual(await response.json(), first.data);
  return first;
}

async function verifyPrivate(version) {
  const path = "/api/v1/versions/" + version + "/private-";
  await page.goto(origin + "/#releases");
  await shown("無法讀取發布紀錄");
  await page.getByRole("link", { name: "審核私有版本" }).click();
  const input = page.getByLabel("凍結版本 ID");
  const inspect = button("核對版本");
  await input.fill("invalid");
  assert.ok(await inspect.isDisabled());
  await input.fill(version);
  const read = async () => {
    const [response] = await Promise.all([
      page.waitForResponse(r => r.url() === origin + path + "review"), inspect.click(),
    ]);
    assert.equal(response.headers()["cache-control"], "no-store");
    const r = await response.json();
    assert.doesNotMatch(JSON.stringify(r), /127\.0\.0\.1|secret:|review-fast|github__read_pr|Summarize a pull request|fixture-pr-read/);
    await shown(r.reviewDigest);
    await shown(r.bindingDigest);
    await shown("尚無生效版本");
    return r;
  };
  const approve = button("核准此版本");
  const consent = page.getByLabel("我已核對私有目標、版本與審核摘要");
  const original = await read();
  await button("重新核對版本").click();
  await page.route(origin + path + "review", route => route.fulfill({ json: { ...original, expiresAt: 1 } }), { times: 1 });
  await inspect.click();
  await shown("核准期限已過，請重新核對版本。");
  assert.ok(await consent.isDisabled());
  await button("重新核對版本").click();
  await read();
  assert.ok(await approve.isDisabled());
  await consent.check();
  await page.route(origin + path + "approvals", route => route.fulfill({ status: 409, body: "" }), { times: 1 });
  await approve.click();
  await shown("審核資料已變更或核准已使用。請重新核對版本。");
  assert.equal(await consent.count(), 0);
  const review = await read();
  assert.ok(!await consent.isChecked());
  await shot("private-review");
  await page.setViewportSize({ width: 375, height: 812 });
  await shot("private-review-mobile");
  await consent.check();

  const approved = await lostReply(path + "approvals", approve,
    { reviewDigest: review.reviewDigest, expiresAt: review.expiresAt }, 200);
  await shown("已核准，等待排隊");
  const approvalId = approved.data.approvalId;
  await shown(approvalId);
  assert.ok(requests.every(r => r.path !== path + "jobs"));
  const queued = await lostReply(path + "jobs", button("排入私有註冊佇列"), { approvalId }, 202);
  assert.notEqual(approved.key, queued.key);
  await shown("私有註冊已排隊");
  await shown(queued.data.jobId);
  assert.equal(await button("排入私有註冊佇列").count(), 0);
  assert.equal(await page.getByText("已生效", { exact: true }).count(), 0);
  await shot("private-queued-mobile");
  for (const r of requests) {
    assert.ok(["/api/v1/me", "/api/v1/releases", path + "review", path + "approvals", path + "jobs"].includes(r.path));
    if (r.path.startsWith(path)) assert.equal(r.headers["x-csrf-token"], "fixture-only");
    assert.ok(!r.headers.authorization);
  }
  assert.deepEqual(failures, []);
  console.error("Private registration review and replay passed");
}

async function verifyWorkflowRelease(version, source, current) {
  const base = "/api/v1/workflow-releases/" + version;
  const path = source ? base + "/rollback/" + source : base;
  await page.goto(origin + "/#releases");
  await page.getByRole("link", { name: "工作流程發布" }).click();
  const inspect = button("核對發布條件");
  await page.getByLabel("工作流程版本 ID").fill(version);
  const conflict = "發布條件已變更或回滾來源不符。請重新核對版本與工作 ID。";
  if (source) {
    // A draining version cannot be promoted or restored from the active job.
    await inspect.click();
    await shown(conflict);
    await page.getByRole("combobox", { name: "操作" }).selectOption("rollback");
    assert.ok(await inspect.isDisabled());
    const input = page.getByLabel("回滾來源工作 ID");
    await input.fill(current);
    await inspect.click();
    await shown(conflict);
    await input.fill(source);
  }
  const [response] = await Promise.all([
    page.waitForResponse(r => r.url() === origin + path), inspect.click(),
  ]);
  assert.equal(response.status(), 200);
  const review = await response.json();
  const m = review.manifest;
  assert.equal(m.versionId, version);
  assert.equal(m.rollbackOf?.jobId ?? "", source);
  assert.equal(m.baseline?.jobId ?? "", current);
  await shown(review.reviewDigest);
  await page.getByText("核對測試與綁定證據").click();
  await shown(m.testEvent);
  await shown(m.privateBinding);
  await shown(m.profile);
  await shown(m.cardDigest);
  if (source) {
    await shown(current);
    await shown(source);
    await shown("目前生效版本");
    await shown("回滾來源");
  } else await shown("目前尚無生效版本。");
  const approve = button(source ? "核准工作流程回滾並排隊" : "核准工作流程發布並排隊");
  const consent = page.getByRole("checkbox");
  assert.ok(await approve.isDisabled());
  await shot(source ? "workflow-rollback" : "workflow-promotion");
  await page.setViewportSize({ width: 375, height: 812 });
  await shot(source ? "workflow-rollback-mobile" : "workflow-promotion-mobile");
  await consent.check();
  // A stale submission must discard the old confirmation before a fresh review.
  await page.route(origin + path, route => route.fulfill({ status: 409, body: "" }), { times: 1 });
  await approve.click();
  await shown(conflict);
  assert.equal(await consent.count(), 0);
  // Do not trust a review for a different version or rollback job.
  const wrong = source ? { rollbackOf: { ...m.rollbackOf, jobId: current } } : { versionId: m.testEvent };
  await page.route(origin + path, route => route.fulfill({ json: { ...review, manifest: { ...m, ...wrong } } }), { times: 1 });
  await inspect.click();
  await shown(conflict);
  assert.equal(await consent.count(), 0);
  const [fresh] = await Promise.all([
    page.waitForResponse(r => r.url() === origin + path), inspect.click(),
  ]);
  const { reviewDigest, expiresAt } = await fresh.json();
  await shown(reviewDigest);
  assert.ok(!await consent.isChecked());
  await consent.check();
  const queued = await lostReply(path, approve, { reviewDigest, expiresAt }, 202);
  await shown(source ? "工作流程回滾已排隊" : "工作流程發布已排隊");
  await shown(queued.data.jobId);
  assert.equal(queued.data.rollbackOf ?? "", source);
  assert.equal(await approve.count(), 0);
  await shot(source ? "workflow-rollback-queued" : "workflow-promotion-queued");
  assert.equal(requests.filter(r => r.method === "POST").length, 1);
  for (const r of requests) {
    assert.ok(["/api/v1/me", "/api/v1/releases", base, path, base + "/rollback/" + current].includes(r.path));
    if (r.path.startsWith(base)) assert.equal(r.headers["x-csrf-token"], "fixture-only");
    assert.ok(!r.headers.authorization);
  }
  assert.deepEqual(failures, []);
  console.error("Workflow release review and replay passed", source ? "rollback" : "promotion");
}

async function verifyReleases(mode, version) {
  if (mode === "workflow") return verifyWorkflowRelease(version, process.argv[6], process.argv[7]);
  if (mode === "private") return verifyPrivate(version);
  await page.goto(origin + "/#releases");
  await shown("測試通過");
  if (mode === "rollback" || mode === "blocked") {
    await page.locator(".release-select select").selectOption({ index: 1 });
  }
  if (mode === "rollback") {
    await shown("已停止接收新任務");
    await button("核對回滾差異").click();
    await shown("核准模擬回滾");
    const confirm = button("核准回滾並排入佇列");
    assert.ok(await confirm.isDisabled());
    await page.getByRole("checkbox", { name: "我已核對目標環境與版本摘要" }).check();
    await confirm.click();
    await shown("回滾工作已建立");
    await shown("等待註冊");
    const writes = requests.filter(r => r.method === "POST");
    assert.equal(writes.length, 1);
    assert.match(writes[0].path, /^\/api\/v1\/releases\/[a-f0-9-]{36}\/rollback$/);
    assert.equal(JSON.parse(writes[0].body).versionId, version);
    assert.deepEqual(failures, []);
    return;
  }
  if (["unknown", "pending", "active", "blocked"].includes(mode)) {
    const badge = { unknown: "等待核對結果", pending: "等待節點回報", active: "已生效", blocked: "已阻擋" };
    await shown(badge[mode]);
    assert.equal(await page.getByText("已生效", { exact: true }).count(), Number(mode === "active"));
    if (mode === "active") {
      await shown("target-1");
      await page.getByText(/^smoke-[a-f0-9-]{36}$/).waitFor();
    }
    if (mode === "blocked") await page.getByText(/拒絕修訂.*node-b/).waitFor();
    assert.equal(requests.filter(r => r.method === "POST").length, 0);
    assert.deepEqual(failures, []);
    await shot("release-" + mode);
    return;
  }
  await shown("工具結構摘要");
  await shown("記憶模式");
  await shown("版本摘要");
  await shown("部署識別");
  await shown("執行映像摘要");
  const approve = button("核准並排入佇列");
  const consent = page.getByRole("checkbox", { name: "我已核對目標環境與版本摘要" });
  assert.ok(await approve.isDisabled());
  await shot("release-" + mode);
  if (["ready", "missing", "cost", "gap"].includes(mode)) await verifyEvaluation(mode);
  else assert.equal(await page.locator(".evaluation").count(), 0);
  if (mode !== "approve" && mode !== "ready") {
    if (mode === "retest") await shown("需重測");
    assert.ok(await consent.isDisabled());
    assert.equal(requests.filter(r => r.method === "POST").length, 0);
  } else {
    await page.setViewportSize({ width: 375, height: 812 });
    const links = await page.getByRole("navigation").getByRole("link").all();
    assert.deepEqual(await Promise.all(links.map(link => link.getAttribute("href"))),
      ["#builder", "#connections", "#playground", "#releases", "#runs", "#skills", "#workflows"]);
    const boxes = await Promise.all(links.map(link => link.boundingBox()));
    const rows = [...new Set(boxes.map(box => box.y))];
    assert.equal(rows.length, 2);
    assert.deepEqual(rows.map(y => boxes.filter(box => box.y === y).length), [4, 3]);
    assert.ok(boxes[3].y + boxes[3].height <= boxes[4].y);
    for (const link of links) {
      assert.ok(await link.evaluate(el => el.scrollWidth <= el.clientWidth));
    }
    assert.ok(boxes.every(box => box.x >= 0 && box.x + box.width <= 375));
    await shot("release-mobile");
    await consent.check();
    await approve.click();
    await shown("發布工作已建立");
    await shown("等待註冊");
    await shot("release-queued");
    const write = requests.filter(r => r.method === "POST");
    assert.equal(write.length, 1);
    assert.equal(write[0].path, "/api/v1/versions/" + version + "/releases");
    assert.match(write[0].headers["idempotency-key"], /^[0-9a-f-]{36}$/);
    const approval = JSON.parse(write[0].body);
    assert.deepEqual(Object.keys(approval).sort(), ["expiresAt", "reviewDigest"]);
    assert.match(approval.reviewDigest, /^sha256:[a-f0-9]{64}$/);
    await page.reload();
    await shown("發布工作已建立");
    await shown("等待註冊");
    await shown(approval.reviewDigest);
    assert.equal(await approve.count(), 0);
    assert.equal(requests.filter(r => r.method === "POST").length, 1);
    assert.equal(requests.filter(r => r.path.startsWith("/api/v1/releases/")).length, 1);
  }
  for (const r of requests) {
    if (r.path === "/api/v1/me") assert.equal(r.method, "GET");
    assert.match(r.path, /^\/api\/v1\/(me|releases(\/[a-f0-9-]{36})?|versions\/[a-f0-9-]{36}\/(release-review|releases))$/);
    assert.ok(!r.headers.authorization);
  }
  assert.deepEqual(failures, []);
  console.error("Publisher review passed", mode);
}

try {
  console.error("Studio browser", browser.version());
  if (releases) await verifyReleases(process.argv[4], process.argv[5]);
  else if (process.argv[3] === "bindings") await verifyBindings({ page, origin, button, shot, shown, requests, failures });
  else if (process.argv[3]) await verifySessions(process.argv[3]);
  else await verifyStudio();
} finally {
  await browser.close();
}
