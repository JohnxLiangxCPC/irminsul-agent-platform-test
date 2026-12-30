import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { resolve } from "node:path";
import { test } from "node:test";
import { chromium } from "playwright-core";

test("Portal uses its own origin, recovers from denial and clears identity on logout", async t => {
  const executablePath = ["/usr/bin/google-chrome", "/usr/bin/chromium"].find(existsSync);
  assert.ok(executablePath, "Install Chrome or Chromium");
  const browser = await chromium.launch({ executablePath });
  t.after(() => browser.close());
  const page = await browser.newPage({ serviceWorkers: "block" });
  page.setDefaultTimeout(6000);
  const origin = "https://portal.invalid";
  const failures = [];
  const signedOut = { status: 401, json: { providers: [{ id: "company", name: "星河" }] } };
  let reply = signedOut;
  let logouts = 0;
  page.on("pageerror", error => failures.push(error.message));
  await page.route("**/*", async route => {
    const req = route.request();
    const { pathname, origin: target } = new URL(req.url());
    if (target === origin && !req.headers().authorization) {
      if (req.method() === "GET") {
        if (["/", "/app.js", "/app.css"].includes(pathname)) {
          return route.fulfill({ path: resolve("portal/dist" + (pathname === "/" ? "/index.html" : pathname)) });
        }
        if (pathname === "/portal/v1/me") return route.fulfill(reply);
      }
      if (pathname === "/auth/logout" && req.method() === "POST" &&
          req.headers()["x-csrf-token"] === "fixture-csrf" && !req.postData()) {
        logouts++;
        reply = signedOut;
        return route.fulfill({ status: 204 });
      }
    }
    failures.push(req.method() + " " + pathname);
    return route.abort();
  });

  const signIn = page.getByRole("link", { name: "使用 星河 登入" });
  const shown = name => page.getByRole("heading", { name, exact: true }).waitFor();
  for (const width of [360, 768, 1280, 1440]) {
    await page.setViewportSize({ width, height: 800 });
    await page.goto(origin);
    await signIn.waitFor();
    assert.equal(await signIn.getAttribute("href"), "/auth/login?provider=company&returnTo=%2F");
    await page.keyboard.press("Tab");
    assert.ok(await signIn.evaluate(link => document.activeElement === link));
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    if (process.env.PORTAL_SCREENSHOTS) {
      await page.screenshot({ path: resolve(process.env.PORTAL_SCREENSHOTS, "portal-" + width + ".png") });
    }
  }
  reply = { status: 401, json: { providers: [{ id: "//other.invalid", name: "bad" }] } };
  await page.reload();
  await shown("無法連上工作區");
  assert.equal(await page.getByRole("link").count(), 0);
  const retry = () => page.getByRole("button", { name: "重新檢查" }).click();
  reply = { status: 403, json: { code: "denied" } };
  await retry();
  await shown("沒有工作區權限");
  reply = { status: 302, headers: { location: origin + "/api/v1/agents" } };
  await retry();
  await shown("無法連上工作區");
  reply = { status: 200, json: {
    subject: "fixture-subject", displayName: "<img src=x>", workspace: "星河專案",
    csrfToken: "fixture-csrf", capabilities: [],
  } };
  await retry();
  await page.getByText("星河專案", { exact: true }).waitFor();
  await shown("沒有代理存取權限");
  await page.getByText("<img src=x>", { exact: true }).waitFor();
  assert.equal(await page.locator("img").count(), 0);
  assert.doesNotMatch(await page.content(), /fixture-csrf|fixture-subject/);
  await page.getByRole("button", { name: "登出" }).click();
  await signIn.waitFor();
  assert.equal(logouts, 1);
  assert.doesNotMatch(await page.content(), /星河專案|img src/);
  assert.deepEqual(await page.evaluate(() => [localStorage.length, sessionStorage.length]), [0, 0]);
  assert.deepEqual(failures, []);
});
