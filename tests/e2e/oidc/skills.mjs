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

export async function skillReviews(author, peer) {
  const button = (page, name) => page.getByRole("button", { name, exact: true });
  const click = (page, name) => button(page, name).click();
  const shown = (page, text) => page.getByText(text, { exact: true }).first().waitFor();
  const feedback = "Private feedback · <em>Clarify limits</em>";
  const history = page => page.getByRole("region", { name: "審核紀錄" });
  const edit = async text => {
    await click(author, "編輯草稿");
    await author.getByLabel("references/checklist.md", { exact: true }).fill(text);
    await click(author, "儲存修訂");
    await button(author, "送交審核").waitFor();
  };
  const submit = async () => {
    await click(author, "送交審核");
    await button(author, "已送審").waitFor();
    assert.ok(await button(author, "已送審").isDisabled());
  };
  await submit();
  await click(author, "審核佇列");
  await shown(author, "作者、修改者與送審人無法審核自己的內容。");
  for (const name of ["要求修改", "拒絕"]) assert.ok(await button(author, name).isDisabled());
  assert.ok(await author.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
  await click(author, "返回草稿");
  await peer.getByRole("link", { name: "Skills", exact: true }).click();
  await click(peer, "審核佇列");
  const card = peer.getByRole("region", { name: "修訂內容" });
  const reason = peer.getByLabel("審核理由");
  await card.getByText(/^git:review@[a-f0-9]{40,64}$/).waitFor();
  assert.match(await card.innerText(), /github__list_files/);
  assert.equal(await card.locator("details").count(), 2);
  assert.ok(await button(peer, "要求修改").isDisabled());
  await reason.fill(feedback);
  await click(peer, "要求修改");
  await history(peer).getByText(feedback, { exact: true }).waitFor();
  assert.equal(await history(peer).locator("em").count(), 0);
  await author.getByLabel("草稿名稱").fill("code-review");
  await click(author, "開啟");
  await history(author).getByText(feedback, { exact: true }).waitFor();
  await edit("# Retry checklist\n\nLimit to three attempts.");
  await submit();
  await click(peer, "重新整理");
  await card.getByText("修訂差異", { exact: true }).waitFor();
  assert.equal(await card.locator("details").count(), 1);
  assert.match(await card.locator("ins").innerText(), /three attempts/);
  await click(peer, "顯示全部內容");
  await card.getByText("全部內容", { exact: true }).waitFor();
  assert.equal(await card.locator("details").count(), 2);
  await reason.fill("Private feedback · obsolete");
  await edit("# Retry checklist\n\nCount all attempts.");
  await click(peer, "拒絕");
  await peer.getByRole("alert").getByText(/送審已失效/).waitFor();
  assert.equal(await reason.count(), 0);
  await submit();
  await click(peer, "重新整理");
  await history(peer).getByText("已有新修訂").waitFor();
  await reason.fill("Private feedback · insufficient");
  await click(peer, "拒絕");
  await history(peer).getByText("已拒絕").waitFor();
  await click(peer, "檢視 #2");
  await card.getByText("#2", { exact: true }).waitFor();
  assert.equal(await reason.count(), 0);
  assert.deepEqual(await peer.evaluate(() => [localStorage.length, sessionStorage.length]), [0, 0]);
  console.log("S02 verified independent review, private feedback, exact diffs and stale-tab denial");
}
