import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { chromium } from "playwright-core";

const origin = process.argv[2];
assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/);
const executablePath = ["/usr/bin/google-chrome", "/usr/bin/chromium"].find(existsSync);
assert.ok(executablePath, "Install Chrome or Chromium");
const browser = await chromium.launch({ executablePath });
const context = await browser.newContext({ viewport: { width: 1360, height: 960 }, serviceWorkers: "block" });
const page = await context.newPage();
page.setDefaultTimeout(10000);
const errors = [],
  sent = [];
page.on("pageerror", (err) => errors.push(err.message));
let declineNext = false;
page.on("dialog", (dialog) => {
  if (!declineNext) return dialog.accept();
  declineNext = false;
  return dialog.dismiss();
});
await context.route("**/*", async (route) => {
  const req = route.request(),
    url = new URL(req.url());
  const workflow =
    url.pathname.startsWith("/api/v1/workflows/") ||
    (req.method() === "GET" && url.pathname.startsWith("/api/v1/skills/code-review/versions"));
  if (
    url.origin !== origin ||
    (!workflow && !["/", "/app.js", "/app.css", "/api/v1/me"].includes(url.pathname))
  ) {
    errors.push("Unexpected request");
    return route.abort();
  }
  if (workflow) {
    if (req.headers()["x-csrf-token"] !== "fixture-only") errors.push("Unbound request");
    sent.push([req.method(), url.pathname]);
  }
  return route.continue();
});

const button = (name) => page.getByRole("button", { name, exact: true });
const field = (name) => page.getByLabel(name, { exact: true });
const click = (name) => button(name).click();
const shown = (text) => page.getByText(text, { exact: true }).first().waitFor();
const history = page.locator(".wf-history");
async function shot(name) {
  assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), name);
  if (process.env.STUDIO_SCREENSHOTS) {
    await page.screenshot({ path: process.env.STUDIO_SCREENSHOTS + "/" + name + ".png", fullPage: true });
  }
}
async function save() {
  await click("驗證");
  await button("驗證通過").waitFor();
  await click("儲存");
  await shown("已儲存");
}
async function register() {
  await click("註冊私有版本");
  await shown("已註冊");
  await click("私有測試");
}
async function run(scenario, phase, timeout = 10000) {
  await field("測試情境").selectOption(scenario);
  const previous = page.url();
  await click("開始私有測試");
  await page.waitForURL((url) => url.href !== previous);
  await history.locator('[data-phase="' + phase + '"]').waitFor({ timeout });
}
const taskId = () => new URL(page.url()).hash.split("/").at(-1);
const taskPath = id => origin + "/api/v1/workflows/tests/" + id;
const lookup = field("任務識別碼");
let guideId;
async function openTask(id) {
  await lookup.fill(id);
  await click("開啟任務");
}
async function lookupGuide() {
  guideId = taskId();
  const start = sent.length;
  await click("關閉歷程");
  assert.ok(!page.url().includes(guideId));
  assert.equal(await history.locator(".wf-answer").count(), 0);
  for (const bad of ["not-an-id", guideId.replaceAll("-", ""), guideId + "/decision", "abcdefgh-" + "-".repeat(27)]) {
    await lookup.fill(bad);
    assert.ok(await button("開啟任務").isDisabled());
  }
  assert.equal(sent.length, start);
  const missing = "11111111-1111-4111-8111-111111111111";
  await openTask(missing);
  await shown("找不到可存取的任務。");
  assert.ok(!page.url().includes(missing));
  await page.route(taskPath(guideId), async route => {
    const response = await route.fetch();
    const data = await response.json();
    await route.fulfill({ response, json: { ...data, task_id: missing } });
  }, { times: 1 });
  await openTask(guideId);
  await shown("無法確認任務與版本，請重新查詢。");
  assert.equal(await history.locator(".wf-visit, .wf-answer").count(), 0);
  await lookup.fill("  " + guideId.toUpperCase() + " ");
  await lookup.press("Enter");
  await shown("Recovery guide 3");
  assert.equal(taskId(), guideId);
  assert.match(await history.innerText(), /revise-guide/);
  await shown("私有版本 v2");
  assert.ok(sent.slice(start).every(([method]) => method === "GET"));
}
async function switchTasks() {
  const current = taskId();
  const start = sent.length;
  let release, received;
  const held = new Promise(resolve => { release = resolve; });
  const ready = new Promise(resolve => { received = resolve; });
  await page.route(taskPath(current), async route => {
    const response = await route.fetch();
    received();
    await held;
    await route.fulfill({ response });
  }, { times: 1 });
  await openTask(current);
  await ready;
  await openTask(guideId);
  await shown("Recovery guide 3");
  const done = page.waitForResponse(taskPath(current));
  release();
  await done;
  await shown("此歷程屬於另一個版本。下一次測試將使用 pr-risk v1。");
  await shot("workflow-lookup-mobile");
  assert.match(await history.innerText(), /revise-guide/);
  assert.doesNotMatch(await history.innerText(), /manual review required/);
  assert.equal(taskId(), guideId);
  assert.equal(await field("number").inputValue(), "123");
  assert.ok(sent.slice(start).every(([method]) => method === "GET"));
}
async function nested() {
  await page.setViewportSize({ width: 1360, height: 960 });
  await field("切換流程").selectOption("nested-guide");
  await click("節點 分數路由");
  await shown("迴圈與返回內容 · 3 輪");
  await click("節點 發布條件判斷");
  await shown("迴圈與返回內容 · 2 輪");
  await shot("nested");
  await save();
  await register();
  await field("切換流程").selectOption("guide-parent");
  await click("節點 執行子工作流");
  await click("載入私有版本");
  await click("固定 v1");
  await shot("child");
  await save();
  await register();
  // Two outer passes with three drafts each and a final parent checkpoint.
  await run("default", "succeeded", 30000);
  await shown("Recovery guide 3");
  const child = history.locator(".wf-visit details").filter({ hasText: "第 1 層子工作流 · succeeded" });
  await child.locator("summary").click();
  assert.equal(await child.getByText("返回 撰寫草稿", { exact: true }).count(), 4);
  assert.equal(await child.getByText("返回 研究需求", { exact: true }).count(), 1);
  assert.match(await child.innerText(), /父造訪 [0-9a-f-]{36}/);
  assert.match(await child.innerText(), /回執 [0-9a-f-]{36}/);
  await page.setViewportSize({ width: 375, height: 812 });
  await shot("child-mobile");
}
async function parallel() {
  await page.setViewportSize({ width: 1360, height: 960 });
  await field("切換流程").selectOption("parallel-pr");
  await click("節點 彙整審查資料");
  await shown("全部成功後合併");
  await field("新增分支名稱").fill("extra");
  await click("新增分支");
  await field("新增合併欄位名稱").fill("patch");
  await click("新增合併欄位");
  await field("patch 來源").selectOption("extra.text");
  await field("diff 來源").selectOption("research.notes");
  assert.match(await page.locator("body").innerText(), /請合併 read 的輸出/);
  await field("diff 來源").selectOption("read.text");
  await shot("parallel");
  await save();
  await register();
  await run("default", "succeeded");
  await shown("Synthetic PR report");
  await shown("Check the previous deployment.");
  const join = history.locator(".wf-visit details").filter({ hasText: "所有分支已合併" });
  await join.locator("summary").click();
  const branches = join.locator(".wf-record");
  assert.equal(await branches.count(), 3);
  for (const [i, name] of ["extra", "read", "research"].entries()) {
    const row = await branches.nth(i).innerText();
    assert.ok(row.startsWith(name + " · "));
    assert.match(row, /completed/);
    assert.match(row, /回執 [0-9a-f-]{36}/);
  }
  await page.setViewportSize({ width: 375, height: 812 });
  await shot("parallel-mobile");
  await run("denied", "failed");
  assert.match(await history.innerText(), /閘道拒絕/);
  assert.equal(await history.locator(".wf-answer").count(), 0);
  await run("invalid", "review_required");
  assert.match(await history.innerText(), /回傳內容不符合結構/);
  assert.equal(await history.locator(".wf-answer").count(), 0);
}
async function specialist() {
  await field("切換流程").selectOption("pr-specialist");
  await click("節點 委派專家");
  await shown("私有代理 · pr-reviewer");
  await shot("specialist");
  await save();
  await register();
  await field("number").fill("123");
  await run("default", "succeeded");
  await shown("specialist reviewed");
  const child = history
    .locator(".wf-visit details")
    .filter({ hasText: "委派專家" })
    .filter({ hasText: "子任務" });
  await child.locator("summary").click();
  assert.match(await child.innerText(), /專家版本/);
  assert.match(await child.innerText(), /專家執行識別碼/);
  await page.setViewportSize({ width: 375, height: 812 });
  await shot("specialist-mobile");
  await field("number").fill("124");
  await run("default", "succeeded");
  await shown("reviewed");
  assert.equal(await history.getByText("子任務", { exact: true }).count(), 0);
  await field("number").fill("123");
  await run("specialist-unknown", "review_required");
  assert.match(await history.innerText(), /執行結果不明/);
  assert.equal(await history.locator(".wf-answer").count(), 0);
}
async function guide() {
  await page.goto(origin + "/#workflows");
  await button("節點 分數路由").waitFor();
  await shot("guide");
  for (const [score, destination] of [
    [0, "返回 研究需求"],
    [59, "返回 研究需求"],
    [60, "返回 撰寫草稿"],
    [89, "返回 撰寫草稿"],
    [90, "前往 回傳結果"],
    [100, "前往 回傳結果"],
  ]) {
    await field("模擬輸入").fill(String(score));
    await page.locator(".wf-probe").getByText(destination).waitFor();
  }
  await field("improve 上限").fill("90");
  assert.match(await page.getByRole("alert").innerText(), /重疊/);
  assert.ok(await button("驗證").isDisabled());
  await field("improve 上限").fill("89");
  await click("連接返回 improve");
  await click("節點 接收輸入");
  assert.match(await page.getByRole("alert").innerText(), /較早/);
  await click("節點 研究需求");
  assert.equal(await field("improve 目標").inputValue(), "return/research");
  await click("步驟");
  await click("連接返回 improve");
  await page.locator(".wf-list button").filter({ hasText: "writer" }).first().press("Enter");
  assert.equal(await field("improve 目標").inputValue(), "return/writer");
  await page.getByText(/迴圈與返回內容/).click();
  assert.equal(await field("返回內容").inputValue(), "feedback");
  await field("返回內容").selectOption("append");
  await field("保留筆數").fill("2");
  await field("返回內容").selectOption("feedback");
  await click("畫布");
  await save();
  await click("節點 撰寫草稿");
  assert.equal(await field("模型別名").inputValue(), "review-fast");
  await field("模型指令").fill("Improve the deployment guide.");
  await click("私有測試");
  assert.ok(await button("開始私有測試").isDisabled());
  await click("流程設計");
  await save();
  await click("版本比較");
  await shown("nodes.writer.instructions");
  await shown("Improve the deployment guide.");
  await click("流程設計");
  await register();
  await run("default", "succeeded");
  await shown("Recovery guide 3");
  assert.equal(
    await history
      .locator("h3")
      .filter({ hasText: /第 \d 輪/ })
      .count(),
    3,
  );
  assert.equal(await history.locator(".wf-visit").count(), 12);
  assert.equal(await history.locator("em").filter({ hasText: "improve" }).count(), 2);
  assert.match(await history.innerText(), /剩餘.*Token/);
  await history.locator("details summary").nth(1).click();
  await shown("回執");
  await shot("history");
  await lookupGuide();
  await page.reload();
  await shown("Recovery guide 3");
  await run("stalled", "review_required");
  assert.match(await history.innerText(), /分數持續未改善/);
  await run("alternating", "working");
  const active = taskId();
  await click("關閉歷程");
  await openTask(active);
  await history.getByText(/第 2 輪/).waitFor();
  await click("取消執行");
  await shown("已取消");
}
const newFlow = page.getByText("新建或開啟", { exact: true });
const identifier = field("流程識別碼");
const template = field("起始範本");
async function namedWorkflow() {
  const start = sent.length;
  await click("流程設計");
  await click("節點 撰寫草稿");
  const instructions = field("模型指令");
  assert.equal(await instructions.inputValue(), "Improve the deployment guide.");
  await instructions.fill("Keep these edits until I confirm.");
  await newFlow.click();
  await template.selectOption("revise-guide");
  for (const value of ["", "revise-guide", "1guide", "prototype", "guide/child", "a".repeat(65)]) {
    await identifier.fill(value);
    assert.ok(await button("從範本建立").isDisabled());
  }
  await identifier.fill("team-guide");
  await shot("workflow-template");
  declineNext = true;
  await click("從範本建立");
  await button("從範本建立").waitFor();
  await page.waitForFunction(() => !document.querySelector(".wf-open fieldset").disabled);
  assert.ok(!declineNext);
  assert.equal(await instructions.inputValue(), "Keep these edits until I confirm.");
  await page.setViewportSize({ width: 375, height: 812 });
  await shot("workflow-template-mobile");
  await click("從範本建立");
  await page.waitForURL("**/#workflows/team-guide");
  await shown("範本 · 指南修訂迴圈");
  await shown("尚未儲存");
  assert.ok(await button("註冊私有版本").isDisabled());
  assert.ok(sent.slice(start).every(([method]) => method === "GET"));
  await click("節點 撰寫草稿");
  assert.match(await instructions.inputValue(), /^Draft a guide using/);
  await newFlow.click();
  await identifier.fill("revise-guide");
  await template.selectOption("pr-risk");
  await click("從範本建立");
  await shown("這個識別碼已有流程。請更換識別碼，或選擇開啟原流程。");
  assert.equal(await field("切換流程").inputValue(), "team-guide");
  assert.match(await instructions.inputValue(), /^Draft a guide using/);
  await newFlow.click();
  await instructions.fill("Write a short recovery guide.");
  // A second tab also sees the name as available before either authoring session saves.
  const rival = await context.newPage();
  rival.setDefaultTimeout(10000);
  const press = name => rival.getByRole("button", { name, exact: true }).click();
  await rival.goto(origin + "/#workflows/pr-risk");
  await rival.getByText("新建或開啟", { exact: true }).click();
  await rival.getByLabel("流程識別碼").fill("team-guide");
  await rival.getByLabel("起始範本").selectOption("pr-risk");
  await press("從範本建立");
  await rival.waitForURL("**/#workflows/team-guide");
  await press("驗證");
  await rival.getByRole("button", { name: "驗證通過" }).waitFor();
  const put = page.waitForRequest(req => req.method() === "PUT" && req.url().endsWith("/drafts/team-guide"));
  await save();
  const request = await put;
  assert.equal(request.headers()["if-match"], '"0"');
  assert.equal(request.postDataJSON().metadata.name, "team-guide");
  await shown("team-guide · v1");
  const conflict = rival.waitForResponse(response => response.request().method() === "PUT");
  await press("儲存");
  assert.equal((await conflict).status(), 412);
  await rival.getByRole("alert").getByText(/版本已變更/).waitFor();
  await rival.getByText("範本 · PR 風險分流", { exact: true }).waitFor();
  assert.ok(await rival.getByRole("button", { name: "註冊私有版本" }).isDisabled());
  await rival.close();
  await click("私有測試");
  assert.ok(await button("開始私有測試").isDisabled());
  assert.equal(await history.locator(".wf-visit").count(), 0);
  await page.reload();
  await shown("已儲存");
  await click("節點 撰寫草稿");
  assert.equal(await instructions.inputValue(), "Write a short recovery guide.");
  await register();
  await shown("測試目標 · team-guide v1");
  await run("pass", "succeeded");
  await shown("Recovery guide 1");
  assert.match(await history.innerText(), /team-guide/);
  const own = sent.slice(start).filter(([method, path]) => method === "POST" && path.endsWith("/tests"));
  assert.equal(own.length, 1);
  assert.ok(!sent.slice(0, start).some(([, path]) => path === own[0][1]));
  await field("切換流程").selectOption("revise-guide");
  await shown("revise-guide · v2");
  await click("節點 撰寫草稿");
  assert.equal(await instructions.inputValue(), "Improve the deployment guide.");
  await newFlow.click();
  await identifier.fill("team-guide");
  await click("開啟流程");
  await shown("team-guide · v1");
  await shown("已註冊");
  await page.setViewportSize({ width: 1360, height: 960 });
}

async function otherExamples() {
  const start = sent.length;
  for (const source of ["pr-risk", "parallel-pr", "ai-guide", "approval-guide", "nested-guide",
    "pr-specialist", "guide-parent"]) {
    const name = "team-" + source;
    await newFlow.click();
    await identifier.fill(name);
    await template.selectOption(source);
    await click("從範本建立");
    await page.waitForURL("**/#workflows/" + name);
    if (source === "guide-parent") {
      assert.ok(await button("驗證").isDisabled());
      await click("載入私有版本");
      await click("固定 v1");
    }
    const check = page.waitForRequest(req => req.url().endsWith("/workflows/check"));
    await click("驗證");
    assert.equal((await check).postDataJSON().metadata.name, name);
    await button("驗證通過").waitFor();
  }
  assert.ok(sent.slice(start).every(([m, path]) => m === "GET" || path.endsWith("/check")));
  await field("切換流程").selectOption("guide-parent");
  await shown("已註冊");
}

async function pr() {
  await field("切換流程").selectOption("pr-risk");
  await button("節點 風險判斷").waitFor();
  await shot("pr");
  await click("節點 分析風險");
  await field("diff 來源").selectOption("");
  assert.match(await page.getByRole("alert").innerText(), /上游欄位/);
  await field("diff 來源").selectOption("read.text");
  await click("節點 讀取變更");
  assert.equal(await field("唯讀 MCP 工具").inputValue(), "github__read_pr");
  await field("number 來源").selectOption("start.repository");
  await click("驗證");
  assert.match(await page.getByRole("alert").innerText(), /結構|型別/);
  await field("number 來源").selectOption("start.number");
  await click("節點 整理報告");
  await click("新增節點");
  await click("欄位對應");
  await field("節點識別碼").fill("note");
  await click("加入節點");
  await field("text 來源").selectOption("low.message");
  await click("節點 回傳結果");
  await field("report 來源").selectOption("note.text");
  await save();
  await page.setViewportSize({ width: 375, height: 812 });
  await shot("mobile");
  await register();
  await field("number").fill("123");
  const toggle = page.getByText("排程與 Webhook", { exact: true });
  await toggle.click();
  await field("每日時間").fill("07:45");
  await field("時區").fill("Asia/Taipei");
  await field("錯過排程時").selectOption("latest");
  await click("建立排程");
  await shown("每日 07:45 · Asia/Taipei");
  await shown("錯過時只補最近一次 · 已啟用");
  await click("建立 Webhook");
  await shown("觸發條件 · 2");
  assert.match(await page.locator(".wf-triggers code").innerText(), /^\/hooks\/v1\/workflows\/[0-9a-f-]{36}$/);
  await shot("triggers-mobile");
  // Keep the webhook on v1 while later revisions replace the risk instructions.
  await click("停用排程");
  await shown("錯過時只補最近一次 · 已停用");
  await toggle.click();
  await run("default", "succeeded");
  await shown("manual review required");
  await switchTasks();
  await field("number").fill("124");
  await run("default", "succeeded");
  await shown("reviewed");
  assert.match(await history.innerText(), /note/);
  await run("denied", "failed");
  assert.match(await history.innerText(), /閘道拒絕/);
  await run("invalid", "review_required");
  assert.match(await history.innerText(), /回傳內容不符合/);
  await run("retry", "succeeded");
  assert.match(await history.innerText(), /嘗試 2/);
  await shot("mobile-history");
}
async function bindings() {
  const select = (version) => page.locator(".release-row").filter({ hasText: version }).click();
  const changes = page.locator(".binding-preview");
  await click("流程設計");
  await click("節點 分析風險");
  await click("使用 Skill 指令");
  assert.ok(await button("驗證").isDisabled());
  await field("diff 來源").selectOption("start.repository");
  await field("查詢 Skill 名稱").fill("code-review");
  await click("查詢版本");
  await select("1.2.0");
  await changes.getByText("全部內容").waitFor();
  assert.ok(await button("綁定此版本").isDisabled());
  await field("diff 來源").selectOption("read.text");
  await click("綁定此版本");
  await shown("已綁定 1 項");
  await shot("skill-mobile");
  await save();
  await register();
  await run("default", "succeeded");
  await page.setViewportSize({ width: 1360, height: 960 });
  await page.reload();
  await history.locator('[data-phase="succeeded"]').waitFor();
  await click("流程設計");
  await click("節點 分析風險");
  await click("變更版本");
  await select("1.3.0");
  await changes.getByText("修訂差異").waitFor();
  assert.match(await changes.locator("del").innerText(), /Check the attempt limit for 1\.2\.0/);
  assert.match(await changes.locator("ins").innerText(), /Check the attempt limit for 1\.3\.0/);
  await shot("skill-upgrade");
  await click("確認變更版本");
  await save();
  await register();
  await run("default", "succeeded");
}
async function earlierRegistration() {
  const target = page.getByRole("region", { name: "私有測試版本" });
  const draft = origin + "/api/v1/workflows/drafts/pr-risk";
  const first = sent.find(([method, path]) => method === "POST" && path.endsWith("/triggers"))[1];
  const oldCandidate = first.split("/").at(-2);
  const latest = await target.innerText();
  assert.match(latest, /測試目標 · pr-risk v3/);
  assert.ok(!latest.includes(oldCandidate));
  await click("流程設計");
  await click("節點 分析風險");
  await click("改用模型指令");
  await field("模型指令").fill("Pending edits stay in the designer.");
  await click("私有測試");
  await shown("尚未儲存");
  assert.ok(await button("開始私有測試").isDisabled());
  assert.equal(await button("選用 v1").count(), 0);
  const start = sent.length;
  const number = field("修訂號");
  for (const value of ["0", "-1", "2.5", "1e2", "9007199254740992"]) {
    await number.fill(value);
    assert.ok(await button("載入版本").isDisabled());
  }
  await number.fill("99");
  await click("載入版本");
  await shown("找不到可存取的已註冊版本。");
  assert.ok(await button("開始私有測試").isDisabled());
  await click("選用 v3");
  await shown("測試目標 · pr-risk v3");
  assert.equal(await target.innerText(), latest);
  await page.route(draft + "?revision=2", async route => {
    const response = await route.fetch();
    const data = await response.json();
    data[0].digest = "sha256:" + "a".repeat(64);
    await route.fulfill({ response, json: data });
  }, { times: 1 });
  await click("選用 v2");
  await shown("無法確認版本資料，請重新查詢。");
  assert.ok(await button("開始私有測試").isDisabled());
  assert.equal(await page.locator(".wf-triggers").count(), 0);
  await click("選用 v2");
  await shown("測試目標 · pr-risk v2");
  await field("number").fill("124");
  await number.fill("1");
  assert.ok(await button("開始私有測試").isDisabled());
  await number.press("Enter");
  await shown("測試目標 · pr-risk v1");
  assert.ok((await target.innerText()).includes(oldCandidate));
  assert.match(await target.innerText(), /sha256:[a-f0-9]{64}/);
  assert.equal(await field("number").inputValue(), "123");
  await page.getByText("排程與 Webhook", { exact: true }).click();
  await shown("觸發條件 · 2");
  assert.equal(await button("建立排程").count(), 0);
  assert.equal(await button("建立 Webhook").count(), 0);
  await shown("私有版本 v3");
  await shown("此歷程屬於另一個版本。下一次測試將使用 pr-risk v1。");
  await shot("earlier-registration");
  await page.setViewportSize({ width: 375, height: 812 });
  await shot("earlier-registration-mobile");
  declineNext = true;
  await click("停用 Webhook");
  assert.ok(!declineNext);
  assert.ok(sent.slice(start).every(([method]) => method === "GET"));
  await click("停用 Webhook");
  await shown("已停用");
  await run("default", "succeeded");
  await shown("manual review required");
  await shown("私有版本 v1");
  const changes = sent.slice(start).filter(([method]) => method !== "GET");
  assert.equal(changes.length, 2);
  assert.equal(changes[0][0], "DELETE");
  assert.ok(changes[0][1].startsWith(first + "/"));
  assert.deepEqual(changes[1], ["POST", first.replace(/triggers$/, "tests")]);
  await click("流程設計");
  assert.equal(await field("模型指令").inputValue(), "Pending edits stay in the designer.");
  await shown("pr-risk · v3");
  await shown("尚未儲存");
  await page.setViewportSize({ width: 1360, height: 960 });
}
async function decisions() {
  await field("切換流程").selectOption("revise-guide");
  await click("改用 AI 決策");
  await shown("固定路由");
  await button("節點 送交人工審查").waitFor();
  await click("驗證");
  await button("驗證通過").waitFor();
  await field("切換流程").selectOption("ai-guide");
  await page.waitForURL("**/#workflows/ai-guide");
  await shown("固定路由");
  for (const [score, label, target] of [
    [59, "research", "返回 研究需求"],
    [60, "revise", "返回 撰寫草稿"],
    [89, "approve", "分數與建議不符，需人工檢視"],
    [90, "approve", "送交人工審查"],
    [100, "escalate", "需人工檢視"],
  ]) {
    await field("模擬分數").fill(String(score));
    await field("模擬建議").selectOption(label);
    await page.locator(".wf-probe strong").getByText(target, { exact: true }).waitFor();
  }
  await field("revise 返回目標").selectOption("research");
  assert.ok(await button("驗證").isDisabled());
  await page
    .getByRole("alert")
    .getByText(/撰寫之前/)
    .waitFor();
  await click("連接返回 revise");
  await click("節點 撰寫草稿");
  await field("模擬建議").selectOption("approve");
  await shot("ai-guide");
  await page.setViewportSize({ width: 375, height: 812 });
  await shot("ai-mobile");
  await save();
  await register();
  await run("default", "review_required");
  assert.equal(await history.locator("em").filter({ hasText: "revise" }).count(), 2);
  assert.match(await history.innerText(), /等待人工審查，尚未核准/);
  assert.equal(await history.locator(".wf-answer").count(), 0);
  await shot("ai-history");
  await run("ai-escalate", "review_required");
  assert.match(await history.innerText(), /AI 建議交由人工處理/);
  for (const scene of ["ai-conflict", "ai-unauthorized", "ai-forged"]) {
    await run(scene, "review_required");
    assert.match(await history.innerText(), /回傳內容不符合結構/);
    assert.equal(await history.locator(".wf-visit").count(), 4);
    assert.doesNotMatch(await history.innerText(), /Synthetic recovery|Verify rollback|送交人工審查/);
  }
}
async function approvals() {
  await field("切換流程").selectOption("approval-guide");
  await page.waitForURL("**/#workflows/approval-guide");
  await click("節點 等待計時");
  await field("等待秒數").fill("0");
  assert.ok(await button("驗證").isDisabled());
  await field("等待秒數").fill("1");
  await click("節點 送交人工審查");
  await field("核准期限（秒）").fill("120");
  await save();
  await register();
  await run("pass", "working");
  await shown("Recovery guide 1");
  const approval = taskId();
  await lookup.fill(guideId);
  assert.ok(await button("核准").isDisabled());
  assert.ok(await button("取消執行").isDisabled());
  await click("開啟任務");
  await shown("Recovery guide 3");
  assert.equal(await button("核准").count(), 0);
  await page.route(taskPath(approval), async route => {
    const response = await route.fetch();
    const data = await response.json();
    data.approval.version_id = guideId;
    await route.fulfill({ response, json: data });
  }, { times: 1 });
  await openTask(approval);
  await shown("無法確認任務與版本，請重新查詢。");
  assert.equal(await history.locator(".wf-review, .wf-answer").count(), 0);
  await openTask(approval);
  await shown("Recovery guide 1");
  assert.ok(await button("退回修訂").isDisabled());
  await field("退回意見").fill("請補上還原步驟");
  assert.ok(await button("核准").isDisabled());
  await shot("approval-mobile");
  await click("退回修訂");
  await shown("Recovery guide 2");
  assert.equal(await field("退回意見").inputValue(), "");
  await page.setViewportSize({ width: 1360, height: 960 });
  await page.reload();
  await shown("Recovery guide 2");
  await shot("approval");
  await click("核准");
  await history.locator('[data-phase="succeeded"]').waitFor();
  await shown("recorded");
  assert.equal(await history.locator(".wf-review").count(), 0);
  assert.doesNotMatch(await history.innerText(), /Recovery guide|請補上還原步驟/);
  await run("pass", "working");
  await shown("Recovery guide 1");
  await click("拒絕");
  await history.locator('[data-phase="rejected"]').waitFor();
  assert.equal(await history.locator(".wf-answer").count(), 0);
  assert.equal(sent.filter(([m, p]) => m === "POST" && p.endsWith("/decision")).length, 3);
}
try {
  await guide();
  await namedWorkflow();
  await pr();
  await bindings();
  await earlierRegistration();
  await decisions();
  await approvals();
  await specialist();
  await parallel();
  await nested();
  await otherExamples();
  await click("私有測試");
  await page.route(taskPath(guideId), route => route.fulfill({ status: 403, body: "" }), { times: 1 });
  await openTask(guideId);
  await shown("需要專案作者與 sandbox 連線授權。目前只能在本機編輯範例。");
  assert.ok(!page.url().includes(guideId));
  assert.equal(await page.locator(".wf-history, .wf-registration, .wf-triggers").count(), 0);
  await page.reload();
  await shown("已註冊");
  await click("私有測試");
  await page.route(origin + "/api/v1/workflows/drafts/guide-parent?revision=1",
    route => route.fulfill({ status: 403, body: "" }), { times: 1 });
  await field("修訂號").fill("1");
  await click("載入版本");
  await shown("需要專案作者與 sandbox 連線授權。目前只能在本機編輯範例。");
  assert.equal(await page.locator(".wf-history, .wf-registration, .wf-triggers").count(), 0);
  assert.equal(await button("開始私有測試").count(), 0);
  assert.equal(sent.filter(([method, path]) => method === "POST" && path.endsWith("/tests")).length, 26);
  assert.equal(sent.filter(([method, path]) => method === "DELETE" && path.includes("/tests/")).length, 1);
  assert.equal(sent.filter(([method, path]) => method === "DELETE" && path.includes("/triggers/")).length, 2);
  assert.deepEqual(errors, []);
  console.log(
    "Workflow Studio verified private triggers, fixed AI routes, Skill upgrade, human approvals, delegation, parallel joins, nested child returns, historical registration selection, task lookup and isolation, eight named templates, 26 private tasks and cancellation during re-entry",
  );
} catch (e) {
  console.error(errors, (await page.locator("body").innerText()).slice(0, 950));
  throw e;
} finally {
  await browser.close();
}
