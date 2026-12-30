import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { build } from "esbuild";
import { chromium } from "playwright-core";

const [, , origin, versionId] = process.argv;
assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/);
const executablePath = ["/usr/bin/google-chrome", "/usr/bin/chromium"].find(existsSync);
assert.ok(executablePath, "Install Chrome or Chromium");
const browser = await chromium.launch({ executablePath });
const context = await browser.newContext({ viewport: { width: 1360, height: 940 }, serviceWorkers: "block" });
const page = await context.newPage();
page.setDefaultTimeout(8000);
const failures = [];
const requests = [];
page.on("pageerror", error => failures.push(error.message));
await context.route("**/*", async route => {
  const req = route.request();
  const url = new URL(req.url());
  if (url.origin !== origin || /^\/(api\/v1\/(tasks|releases)|a2a|v1|mcp)\b/.test(url.pathname)) {
    failures.push("unexpected destination");
    return route.abort();
  }
  if (url.pathname.startsWith("/api/")) {
    requests.push({ path: url.pathname, method: req.method(), headers: req.headers(), body: req.postData() });
  }
  return route.continue();
});
const button = name => page.getByRole("button", { name, exact: true });
const shown = text => page.getByText(text, { exact: true }).first().waitFor();
const shot = async name => {
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  if (process.env.STUDIO_SCREENSHOTS) {
    await page.screenshot({ path: process.env.STUDIO_SCREENSHOTS + "/" + name + ".png", fullPage: true });
  }
};

try {
  console.log("Studio browser", browser.version());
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
  const created = requests.filter(r => r.path === "/api/v1/agents");
  assert.equal(created.length, 1);
  assert.equal(created[0].method, "POST");
  const draft = JSON.parse(created[0].body);
  assert.deepEqual(draft.spec.memory, { mode: "task" });
  assert.deepEqual(draft.spec.tools, [{ name: "github__read_pr", namespace: "engineering", effect: "read" }]);
  assert.ok(!created[0].body.includes("sandbox"));
  assert.ok(!requests.some(r => r.path.endsWith("/tasks")));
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
  await peer.close();
  await button("儲存草稿").click();
  await page.getByText(/草稿已由其他人更新/).waitFor();
  assert.equal(await page.getByLabel("代理指令").inputValue(), "Review the PR.");

  // Exercise the generated preview operations against a separately approved
  // version. Only the test injects this module, outside the production build.
  const bundle = await build({ entryPoints: ["src/api/studio.ts"], format: "esm", bundle: true, write: false });
  await page.route(origin + "/sdk-test.js", route =>
    route.fulfill({ contentType: "text/javascript", body: bundle.outputFiles[0].text }));
  const task = await page.evaluate(async id => {
    const sdk = await import("/sdk-test.js");
    const handle = await sdk.openPreview(id, crypto.randomUUID());
    return sdk.submitTask(handle.previewId, "Summarize PR 123.", crypto.randomUUID());
  }, versionId);
  assert.equal(task.versionId, versionId);
  assert.equal(task.platformTaskId, "task-1");
  const submissions = requests.filter(r => r.path.endsWith("/tasks"));
  assert.equal(submissions.length, 1);
  assert.equal(submissions[0].path, "/api/v1/previews/" + task.previewId + "/tasks");
  assert.deepEqual(JSON.parse(submissions[0].body), { input: "Summarize PR 123." });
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
  console.log("Connections, Builder, conditional edits, version diff, routing and error states passed");
} finally {
  await browser.close();
}
