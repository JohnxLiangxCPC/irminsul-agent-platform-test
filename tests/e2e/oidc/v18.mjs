import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import http from "node:http";
import { resolve } from "node:path";

const agent = (name, displayName, description, mode = "text/plain") => ({
  name, displayName, description, defaultInputModes: [mode],
  supportedInterfaces: [{ protocolVersion: "1.0", protocolBinding: "JSONRPC", url: "https://hidden.invalid" }],
});
const external = agent("external-translate", "多語翻譯", "將產品文件與郵件翻成指定語言，保留專有名詞。");
const report = agent("report", "數據摘要", "整理報表中的趨勢與重要數字。");
const review = [
  external, report,
  { ...agent("draft", "私人草稿", "尚未發佈"), published: false },
  agent("code-review", "程式碼審閱", "整理合併請求的變更範圍，找出需要複查的地方。"),
  agent("guide", "知識庫助手", "查閱團隊手冊，找到相關流程和參考文件。"),
  agent("meeting", "會議筆記", "從逐字稿整理決議、負責人與待辦事項。"),
  agent("search", "文件搜尋", "搜尋專案文件，快速定位關鍵段落。"),
  agent("visual", "影像辨識", "<img src=x onerror=alert(1)>", "image/png"),
];
const other = [external, report, agent("payroll", "薪資查詢", "僅限另一個專案")];
const token = () => randomBytes(32).toString("base64url");

// The gateway resolves the bearer independently of the browser. The two
// project grants deliberately share a subject and two public agent IDs.
export async function verifyCatalog(browser, { portal, issuer, listen, deploy, login, direct }) {
  const keys = { review: token(), other: token() };
  const errors = [];
  const allowed = new Set(review.map(a => a.name));
  let fault = 0;
  const gateway = http.createServer((req, res) => {
    res.setHeader("x-fixture-revision", "agent-directory-v1");
    if (req.method !== "GET" || req.url !== "/api/v1/agents" || req.headers.cookie) {
      errors.push("unexpected gateway operation");
      return res.writeHead(400).end();
    }
    const project = Object.keys(keys).find(k => req.headers.authorization === "Bearer " + keys[k]);
    if (!project || fault) return res.writeHead(fault || 401).end();
    const data = project === "review" ? review.filter(a => a.published !== false && allowed.has(a.name)) : other;
    res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ data }));
  });
  const port = await listen(gateway);
  async function start(project) {
    await deploy(project, { address: "127.0.0.1:" + port,
      grants: [{ tenant: "north", project, subject: "00000000-0000-4000-8000-000000000018",
        token: keys[project], expiresAt: Math.floor(Date.now() / 1000) + 600 }] });
    const context = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: "block" });
    const page = await context.newPage();
    page.setDefaultTimeout(8000);
    page.on("pageerror", () => errors.push("browser error"));
    await context.route("**/*", route => {
      const req = route.request();
      const url = new URL(req.url());
      if (![portal, issuer].includes(url.origin) || req.headers().authorization ||
          /^\/(api|a2a|v1|mcp)\//.test(url.pathname)) {
        errors.push("unexpected browser destination");
        return route.abort();
      }
      return route.continue();
    });
    const headers = await login(page, project);
    return { page, headers };
  }
  try {
    const { page, headers } = await start("review");
    const button = name => page.getByRole("button", { name, exact: true });
    const shown = name => page.getByText(name, { exact: true }).first().waitFor();
    const empty = async name => assert.equal(await page.getByText(name, { exact: true }).count(), 0);
    const refresh = () => button("重新整理").click();
    const list = "/portal/v1/agents";
    const result = await direct(portal, list, headers);
    assert.equal(result.status, 200);
    assert.equal(result.headers["cache-control"], "no-store");
    assert.doesNotMatch(result.body, /hidden.invalid|supportedInterfaces|薪資查詢|私人草稿/);
    assert.ok(!result.body.includes(keys.review));
    const cursor = JSON.parse(result.body).nextCursor;
    assert.ok(cursor);
    for (const query of ["?project=other", "?q=code&cursor=" + cursor, "?cursor=invalid"]) {
      assert.equal((await direct(portal, list + query, headers)).status, 400);
    }
    await shown("多語翻譯");
    await empty("薪資查詢");
    for (const width of [360, 768, 1280, 1440]) {
      await page.setViewportSize({ width, height: 900 });
      assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
      if (process.env.PORTAL_SCREENSHOTS) {
        await page.screenshot({ path: resolve(process.env.PORTAL_SCREENSHOTS, "catalog-" + width + ".png"), fullPage: true });
      }
    }
    await button("下一頁").click();
    await shown("影像辨識");
    await shown("<img src=x onerror=alert(1)>");
    assert.equal(await page.locator("img").count(), 0);
    await button("上一頁").click();
    await button("多語翻譯").click();
    await shown("純文字");
    await page.reload();
    await shown("僅限這次任務");
    await button("加入收藏 多語翻譯").click();
    await button("移除收藏 多語翻譯").waitFor();
    await button("返回代理目錄").click();
    const search = page.getByRole("textbox");
    await search.fill("薪資");
    await shown("找不到符合的代理");
    await search.fill("專有名詞");
    await shown("多語翻譯");
    await empty("數據摘要");
    await button("清除搜尋").click();
    await button("加入收藏 數據摘要").click();
    await button("移除收藏 數據摘要").waitFor();

    const pin = async (id, method, csrf = true) => page.evaluate(async ({ id, method, proof }) => {
      const path = "/portal/v1/favorites/" + id;
      return (await fetch(path, { method, headers: proof ? { "X-CSRF-Token": proof } : {} })).status;
    }, { id, method, proof: csrf ? headers["x-csrf-token"] : "" });
    assert.equal(await pin("report", "PUT"), 204);
    assert.equal(await pin("payroll", "PUT"), 404);
    assert.equal(await pin("draft", "PUT"), 404);
    assert.equal(await pin("report", "DELETE", false), 403);
    await page.setViewportSize({ width: 360, height: 800 });
    await button("選單").click();
    await page.getByRole("link", { name: "我的收藏" }).click();
    await page.reload();
    await shown("多語翻譯");
    await button("移除收藏 數據摘要").click();
    await page.getByText("數據摘要", { exact: true }).waitFor({ state: "detached" });
    assert.equal(await pin("report", "DELETE"), 204);
    allowed.delete("external-translate");
    const recheck = page.waitForRequest(req => req.headers()["x-portal-poll"] === "1");
    await page.evaluate(() => window.dispatchEvent(new Event("focus")));
    await recheck;
    await shown("尚無可用的收藏");
    await empty("多語翻譯");
    assert.equal(await pin("external-translate", "PUT"), 404);
    await page.goto(portal + "/agents/external-translate");
    await shown("代理已無法使用");
    await button("返回代理目錄").click();
    await shown("程式碼審閱");
    fault = 503;
    await refresh();
    await shown("無法連上工作區");
    await empty("程式碼審閱");
    fault = 0;
    await button("重新檢查").click();
    await shown("程式碼審閱");
    fault = 401;
    await refresh();
    await shown("沒有代理存取權限");
    await empty("程式碼審閱");
    fault = 0;
    await button("登出").click();
    await page.getByRole("link", { name: "使用 測試組織 登入" }).waitFor();
    await page.context().close();

    const second = await start("other");
    const reportPin = second.page.getByRole("button", { name: "加入收藏 數據摘要" });
    await second.page.getByText("薪資查詢", { exact: true }).waitFor();
    assert.equal(await second.page.getByText("程式碼審閱", { exact: true }).count(), 0);
    assert.equal((await direct(portal, list + "?cursor=" + cursor, second.headers)).status, 400);
    await second.page.getByRole("button", { name: "加入收藏 多語翻譯" }).waitFor();
    await reportPin.click();
    await second.page.getByRole("button", { name: "移除收藏 數據摘要" }).waitFor();
    await second.page.getByRole("link", { name: "我的收藏" }).click();
    await second.page.getByText("數據摘要", { exact: true }).waitFor();
    assert.equal(await second.page.getByText("多語翻譯", { exact: true }).count(), 0);
    assert.deepEqual(errors, []);
    console.log("V18 verified two projects, external discovery, scoped search, favorites, revocation and retry");
  } finally {
    gateway.close();
  }
}
