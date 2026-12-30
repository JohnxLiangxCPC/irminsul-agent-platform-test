import assert from "node:assert/strict";

export async function skillDrafts(page, sample) {
  const btn = name => page.getByRole("button", { name, exact: true });
  const open = name => page.getByText(name, { exact: true }).first().waitFor();
  const upload = body => page.getByLabel("選擇套件").setInputFiles({
    name: "skill.json", mimeType: "application/json", buffer: Buffer.from(body),
  });
  const fits = async () => assert.ok(await page.evaluate(() =>
    document.documentElement.scrollWidth <= window.innerWidth));
  await page.setViewportSize({ width: 1360, height: 960 });
  await page.getByRole("link", { name: "Skills", exact: true }).click();
  await open("匯入套件");
  await fits();
  const content = sample.replace("code-review", "private-review");
  for (const invalid of [
    content.replace('"version": "1.2.0",', ""),
    content.replace('"version":', '"version":"1.0.0","version":'),
  ]) {
    await upload(invalid);
    const result = page.waitForResponse(r => r.url().endsWith("/api/v1/skills") && r.status() === 422);
    await btn("驗證並建立草稿").click();
    await result;
    await page.getByRole("alert").waitFor();
  }
  await upload(content);
  await btn("驗證並建立草稿").click();
  await open("private-review · 1.2.0");
  await open("套件驗證通過");
  await btn("編輯草稿").click();
  const file = page.getByLabel("references/checklist.md", { exact: true });
  await file.fill("# Retry checklist\n\nCount attempts.");
  await btn("儲存修訂").click();
  await open("修訂差異");
  const card = page.getByRole("region", { name: "修訂內容" });
  assert.equal(await card.locator("details").count(), 1);
  assert.match(await card.locator("del").innerText(), /Check the attempt limit/);
  assert.match(await card.locator("ins").innerText(), /Count attempts/);
  await fits();
  await page.setViewportSize({ width: 375, height: 844 });
  await fits();
  await btn("顯示全部內容").click();
  await open("全部內容");
  assert.equal(await card.locator("details").count(), 2);
  await page.getByRole("button", { name: /#1 · 1.2.0/ }).click();
  await card.getByText("#1", { exact: true }).waitFor();
  assert.equal(await btn("編輯草稿").count(), 0);
  await page.getByLabel("草稿名稱").fill("code-review");
  await btn("開啟").click();
  await open("code-review · 1.2.0");
  await btn("Git 來源").click();
  await page.getByLabel("專案來源別名").fill("unknown");
  await btn("驗證並新增修訂").click();
  await page.getByRole("alert").waitFor();
  assert.match(await page.getByRole("alert").innerText(), /找不到草稿或 Git 來源/);
  await page.getByLabel("專案來源別名").fill("review");
  await btn("驗證並新增修訂").click();
  await card.getByText(/^git:review@[a-f0-9]{40,64}$/).waitFor();
  await open("檔案未變更");
  assert.match(await card.locator("del").innerText(), /github__read_pr/);
  assert.match(await card.locator("ins").innerText(), /github__list_files/);
  await fits();
  assert.deepEqual(await page.evaluate(() => [localStorage.length, sessionStorage.length]), [0, 0]);
  console.log("S01 verified private imports, revision history and file differences at 1360 and 375 pixels");
}
