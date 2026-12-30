import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { build } from "esbuild";
import { load } from "js-yaml";
import { checkContract, checkPortal } from "../../ci/portal-boundary.mjs";

const contract = () => load(readFileSync("spec/openapi/portal.yaml", "utf8"));

test("Portal operations stay local and require mutation and replay headers", () => {
  checkContract(contract());
  for (const mutate of [
    doc => { doc.paths["/api/v1/agents"] = { post: {} }; },
    doc => { doc.paths["/portal/v1/agents"].post = {}; },
    doc => { doc.paths["/portal/v1/me"].get.servers = [{ url: "https://other.invalid" }]; },
    doc => { doc.components.schemas.Agent.$ref = "irminsul.yaml#/components/schemas/Agent"; },
    doc => { doc.paths["/auth/logout"].post.parameters = []; },
    doc => { doc.paths["/portal/v1/tasks"].post.parameters.pop(); },
  ]) {
    const doc = contract();
    mutate(doc);
    assert.throws(() => checkContract(doc), assert.AssertionError);
  }
});

test("even a discarded Studio import through a shared module fails the Portal build", async () => {
  const result = await build({
    stdin: {
      contents: 'export { createDraft } from "@irminsul/sdk/studio";',
      resolveDir: process.cwd(), sourcefile: "packages/ui/accident.ts",
    },
    bundle: true, metafile: true, write: false,
  });
  assert.throws(() => checkPortal(Object.keys(result.metafile.inputs), []),
    /Unexpected Portal input: packages\/sdk\/generated\/studio\//);
  assert.throws(() => checkPortal(["dashboard/src/api/studio.ts"], []), /Unexpected Portal input/);
});

test("Portal assets exclude management and direct gateway destinations", () => {
  for (const path of ["/api/v1/agents", "/admin", "/a2a", "/mcp"]) {
    assert.throws(() => checkPortal([], [path]), assert.AssertionError);
  }
  const js = app => readFileSync(app + "/dist/app.js", "utf8");
  assert.match(js("dashboard"), /\/api\/v1\/agents/);
  assert.doesNotMatch(js("dashboard"), /\/portal\/v1\//);
  assert.match(js("portal"), /\/portal\/v1\/me/);
  checkPortal([], [js("portal")]);
});
