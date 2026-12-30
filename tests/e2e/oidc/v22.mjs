import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { writeFile } from "node:fs/promises";
import http from "node:http";
import { resolve } from "node:path";
import { text } from "node:stream/consumers";

const agent = (name, displayName, description) => ({
  name, displayName, description, defaultInputModes: ["text/plain"],
  supportedInterfaces: [{ protocolVersion: "1.0", protocolBinding: "JSONRPC", url: "https://hidden.invalid" }],
});
const cards = [
  agent("review", "程式碼審閱", "檢查變更內容，指出可能的風險並建議測試情境。"),
  agent("translate", "多語翻譯", "翻譯產品文件，保留原文的格式與專有名詞。"),
  agent("report", "數據摘要", "整理報表，標示需要追蹤的數字與趨勢。"),
];
const answer = "建議把**重試上限**設為 `3`，避免重複送出請求。\n\n" +
  "請測試連線中斷、逾時與服務恢復，並確認每筆請求只有一份結果。詳見[測試指南](https://example.invalid/guide)。\n\n" +
  "原始輸入範例\n<img src=x onerror=alert(1)>\n[範例](javascript:alert)\n[登入](https://user@hidden.invalid)";

export async function verifyInteractions(browser, { portal, issuer, listen, deploy, login }) {
  const token = randomBytes(32).toString("base64url");
  const errors = [];
  const posts = [];
  const listing = Promise.withResolvers();
  const sending = Promise.withResolvers();
  let mode = "empty";
  let complete = false;
  const gateway = http.createServer(async (req, res) => {
    res.setHeader("x-fixture-revision", "agent-tasks-v1");
    res.setHeader("content-type", "application/json");
    if (req.headers.authorization !== "Bearer " + token || req.headers.cookie || req.headers["x-csrf-token"]) {
      errors.push("unexpected credentials");
      return res.writeHead(403).end();
    }
    if (req.method === "GET" && req.url === "/api/v1/agents") {
      await listing.promise;
      if (mode === "unavailable") return res.writeHead(503).end();
      return res.end(JSON.stringify({ data: mode === "empty" ? [] : cards }));
    }
    const task = { org_id: "north", project_id: "review", schema_version: 1, agent_id: "review",
      version: 1, state: "working" };
    if (req.method === "POST" && req.url === "/api/v1/tasks") {
      const message = JSON.parse(await text(req));
      posts.push(message.input.parts[0].text);
      await sending.promise;
      return res.writeHead(202).end(JSON.stringify({ ...task, task_id: "platform-" + posts.length }));
    }
    if (req.method === "GET" && /^\/api\/v1\/tasks\/platform-[12]$/.test(req.url)) {
      const task_id = req.url.split("/").at(-1);
      return res.end(JSON.stringify({ ...task, task_id, ...(complete ?
        { state: "completed", version: 2, answer, cost_pending: true } : {}) }));
    }
    errors.push("unexpected operation");
    res.writeHead(404).end();
  });
  const port = await listen(gateway);
  const context = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: "block",
    viewport: { width: 360, height: 800 }, reducedMotion: "reduce", timezoneId: "Asia/Taipei" });
  try {
    await deploy("review", { address: "127.0.0.1:" + port, grants: [
      { tenant: "north", project: "review", subject: "00000000-0000-4000-8000-000000000023",
        token, submit: true, manage: true, expiresAt: Math.floor(Date.now() / 1000) + 600 },
    ] });
    const page = await context.newPage();
    page.setDefaultTimeout(15000);
    page.on("pageerror", () => errors.push("browser error"));
    page.on("dialog", async dialog => { errors.push("unexpected dialog"); await dialog.dismiss(); });
    await context.route("**/*", route => {
      if (![portal, issuer].includes(new URL(route.request().url()).origin)) {
        errors.push("unexpected browser destination");
        return route.abort();
      }
      return route.continue();
    });
    const button = name => page.getByRole("button", { name, exact: true });
    const show = label => page.getByText(label, { exact: true }).first().waitFor();
    const press = key => page.keyboard.press(key);
    const focused = target => target.evaluate(node => node === document.activeElement &&
      node.matches(":focus-visible") && getComputedStyle(node).outlineStyle !== "none");
    const tabTo = async (target, reverse = false) => {
      await target.waitFor();
      for (let i = 0; i < 18; i++) {
        if (await focused(target)) return;
        await press(reverse ? "Shift+Tab" : "Tab");
      }
      assert.fail("keyboard focus did not reach " + target);
    };
    const activate = async target => { await tabTo(target); await press("Enter"); };
    const cdp = await context.newCDPSession(page);
    const shot = async (name, fullPage = true) => {
      await page.evaluate(() => document.fonts.ready);
      const { width, height, ratio, scrollWidth } = await page.evaluate(full => ({
        width: innerWidth, height: full ? document.documentElement.scrollHeight : innerHeight,
        ratio: devicePixelRatio, scrollWidth: document.documentElement.scrollWidth,
      }), fullPage);
      assert.ok(scrollWidth <= width, name);
      // Use the same session for emulation and capture. Playwright full-page
      // capture can restore its own viewport before taking a zoomed image.
      const { data } = await cdp.send("Page.captureScreenshot", { format: "png",
        ...(fullPage ? { captureBeyondViewport: true, clip: { x: 0, y: 0, width, height, scale: 1 } } : {}) });
      const png = Buffer.from(data, "base64");
      assert.equal(png.readUInt32BE(16), width * ratio, name);
      assert.equal(png.readUInt32BE(20), height * ratio, name);
      const dir = process.env.PORTAL_SCREENSHOTS;
      if (dir) await writeFile(resolve(dir, "v22-" + name + ".png"), png);
    };
    await login(page, "review");
    await page.locator(".feedback [class=empty]").getByText("正在載入").waitFor();
    await shot("loading");
    listing.resolve();
    await show("尚無可用代理");
    await show("目前沒有符合的任務");
    await shot("empty");
    const menu = button("選單");
    await activate(menu);
    await press("Tab");
    assert.ok(await focused(page.getByRole("link", { name: "代理目錄" })));
    await press("Escape");
    assert.ok(await focused(menu));
    assert.equal(await menu.getAttribute("aria-expanded"), "false");
    mode = "unavailable";
    await activate(button("重新整理"));
    await show("無法連上工作區");
    await tabTo(page.locator(".feedback").getByRole("button", { name: "重新檢查" }));
    await shot("retry");
    mode = "ready";
    await press("Enter");
    const review = button("程式碼審閱");
    await review.waitFor();
    await show("目前沒有符合的任務");
    await page.setViewportSize({ width: 1280, height: 900 });
    await tabTo(review);
    await shot("catalog-1280");
    await press("Enter");
    const input = page.getByRole("textbox", { name: "任務內容" });
    await input.waitFor();
    assert.ok(await focused(button("返回代理目錄")));
    await tabTo(input);

    // Use Chromium's composition buffer. Some keyboards clear isComposing
    // on their final Enter or deliver a key code of 229.
    const composition = [];
    await page.exposeFunction("recordComposition", type => composition.push(type));
    await input.evaluate(node => {
      for (const type of ["compositionstart", "compositionend"]) {
        node.addEventListener(type, () => window.recordComposition(type));
      }
    });
    await page.keyboard.insertText("請檢查");
    await cdp.send("Input.imeSetComposition", { text: "重試上限", selectionStart: 4, selectionEnd: 4 });
    const enter = options => input.evaluate((node, options) => node.dispatchEvent(new KeyboardEvent(
      "keydown", { bubbles: true, cancelable: true, key: "Enter", ...options })), options);
    assert.ok(await enter({ ctrlKey: true, isComposing: true }));
    assert.ok(await enter({ metaKey: true, isComposing: false }));
    await page.keyboard.insertText("重試上限");
    assert.ok(await enter({ ctrlKey: true, keyCode: 229 }));
    assert.ok(await enter({ ctrlKey: true, repeat: true }));
    await press("Enter");
    await page.keyboard.insertText("列出測試情境。");
    const draft = "請檢查重試上限\n列出測試情境。";
    assert.equal(await input.inputValue(), draft);
    assert.deepEqual(composition, ["compositionstart", "compositionend"]);
    assert.equal(posts.length, 0);
    await page.setViewportSize({ width: 360, height: 800 });
    await shot("composer-360");
    await page.setViewportSize({ width: 360, height: 340 });
    await page.waitForFunction(() => {
      const box = document.querySelector("textarea").getBoundingClientRect();
      return box.top >= 0 && box.bottom <= innerHeight;
    });
    await press("Tab");
    assert.ok(await focused(button("提交任務")));
    assert.ok(await button("提交任務").evaluate(node => {
      const box = node.getBoundingClientRect();
      return box.top >= 0 && box.bottom <= innerHeight;
    }));
    await shot("keyboard-360", false);
    await press("Shift+Tab");
    assert.ok(await focused(input));
    await context.setOffline(true);
    await show("目前離線");
    assert.equal(await button("提交任務").count(), 0);
    await context.setOffline(false);
    await input.waitFor();
    assert.equal(await input.inputValue(), draft);
    assert.equal(posts.length, 0);
    await page.setViewportSize({ width: 768, height: 900 });
    await tabTo(input);
    await press("Control+Enter");
    await page.locator(".composer [role=status]").getByText("正在提交…").waitFor();
    assert.ok(await button("正在提交…").isDisabled());
    sending.resolve();
    await show("已提交任務");
    assert.deepEqual(posts, [draft]);
    assert.ok(await focused(page.getByRole("heading", { name: "已提交任務" })));
    await activate(button("查看任務"));
    const progress = page.locator(".task-detail header [role=status]");
    await progress.getByText("執行中").waitFor();
    assert.equal(await progress.getAttribute("aria-live"), "polite");
    assert.ok(await focused(button("返回我的任務")));
    await shot("working-768");
    await context.setOffline(true);
    await show("目前離線。恢復連線後會自動更新任務狀態。");
    assert.equal(await button("取消任務").count(), 0);
    await shot("offline");
    await context.setOffline(false);
    await progress.getByText("執行中").waitFor();
    complete = true;
    await progress.getByText("已完成").waitFor();
    const result = page.locator(".answer");
    assert.equal(await result.locator("img,script,iframe,svg").count(), 0);
    assert.equal(await result.locator("a").count(), 1);
    assert.equal(await result.locator("a").getAttribute("href"), "https://example.invalid/guide");
    assert.match(await result.textContent(), /onerror=alert.*\n.*javascript:alert.*\n.*user@hidden.invalid/);
    assert.equal(await result.locator("strong").textContent(), "重試上限");
    assert.equal(await page.locator(".task-columns details[open]").count(), 0);
    assert.equal(posts.length, 1);
    for (const width of [360, 768, 1280, 1440]) {
      await page.setViewportSize({ width, height: 900 });
      const layout = await page.locator(".task-columns").evaluate(node => {
        const [answer, timeline] = Array.from(node.children, child => child.getBoundingClientRect());
        return { stacked: timeline.top >= answer.bottom, paired: timeline.left >= answer.right };
      });
      assert.ok(width < 1024 ? layout.stacked : layout.paired);
      await shot("result-" + width);
    }
    // Match the CSS viewport and pixel ratio of 1280x900 at 200% zoom.
    await cdp.send("Emulation.setDeviceMetricsOverride", { width: 640, height: 450, deviceScaleFactor: 2, mobile: false });
    assert.deepEqual(await page.evaluate(() => [innerWidth, innerHeight, devicePixelRatio]), [640, 450, 2]);
    assert.ok(await page.locator(".task-columns").evaluate(node =>
      node.lastElementChild.getBoundingClientRect().top >= node.firstElementChild.getBoundingClientRect().bottom));
    await shot("reflow-200");
    await cdp.send("Emulation.clearDeviceMetricsOverride");
    await cdp.send("Emulation.setPageScaleFactor", { pageScaleFactor: 2 });
    await page.waitForFunction(() => visualViewport.scale === 2);
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    await cdp.send("Emulation.setPageScaleFactor", { pageScaleFactor: 1 });
    await page.setViewportSize({ width: 1280, height: 900 });
    await tabTo(result.locator("a"));
    await press("Tab");
    assert.ok(await focused(button("建立另一個任務")));
    await press("Enter");
    await tabTo(input);
    assert.equal(await input.inputValue(), "");
    await page.keyboard.insertText("驗證下一筆任務");
    await press("Meta+Enter");
    await show("已提交任務");
    assert.deepEqual(posts, [draft, "驗證下一筆任務"]);
    await tabTo(button("加入收藏 程式碼審閱"), true);
    await press("Enter");
    await show("登入已逾期");
    await page.getByRole("link", { name: "使用 測試組織 登入" }).waitFor();
    assert.doesNotMatch(await page.content(), /林小安|列出測試情境|程式碼審閱|已提交任務|onerror/);
    assert.deepEqual(await page.evaluate(() => [localStorage.length, sessionStorage.length]), [0, 0]);
    assert.equal((await context.cookies(portal)).length, 0);
    await shot("expired");
    assert.deepEqual(errors, []);
    console.log("V22 verified keyboard focus, IME, two explicit submissions, layout, zoom, offline recovery, result safety and expiry");
  } finally {
    listing.resolve();
    sending.resolve();
    await context.close();
    gateway.close();
  }
}
