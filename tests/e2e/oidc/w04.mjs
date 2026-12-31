import assert from "node:assert/strict";
import { createInterface } from "node:readline";

export async function verifyWorkflow(browser, { portal, issuer, deploy, login, workflowGateway }) {
  const context = await browser.newContext({ ignoreHTTPSErrors: true, serviceWorkers: "block" });
  const input = createInterface({ input: process.stdin });
  const steps = input[Symbol.asyncIterator]();
  const errors = [];
  try {
    await deploy("review", workflowGateway);
    await context.route("**/*", route => {
      const req = route.request();
      if (![portal, issuer].includes(new URL(req.url()).origin) || req.headers().authorization) {
        errors.push("unexpected browser destination or credential");
        return route.abort();
      }
      return route.continue();
    });
    const page = await context.newPage();
    page.setDefaultTimeout(15000);
    page.on("pageerror", () => errors.push("browser error"));
    const button = name => page.getByRole("button", { name, exact: true });
    const status = text => page.locator(".task-detail .status").filter({ hasText: text }).waitFor();
    await login(page, "review");
    const submit = async brief => {
      await button("工作流助理").click();
      await page.getByRole("textbox", { name: "任務內容" }).fill(brief);
      await button("提交任務").click();
      await button("查看任務").click();
      await button("取消任務").waitFor();
      assert.match(page.url(), /\/tasks\/[a-f0-9-]{36}$/);
      assert.doesNotMatch(await page.locator("body").innerText(), /target-fixture|workflow-runtime|sha256:|registrationId/);
      return page.url();
    };
    const first = await submit("請說明應用程式復原步驟");
    console.log("submitted");
    assert.equal((await steps.next()).value, "rolled back");
    await page.reload();
    await status("執行中");
    await page.goto(portal);
    const second = await submit("取消這份指南");
    assert.notEqual(second, first);
    await button("取消任務").click();
    await status("已取消");
    console.log("canceled");
    assert.equal((await steps.next()).value, "resumed");
    await page.goto(first);
    await status("已完成");
    await page.getByText("Recovery guide 3", { exact: true }).waitFor();
    await page.goto(second);
    await status("已取消");
    assert.deepEqual(errors, []);
  } finally {
    input.close();
    await context.close();
  }
}
