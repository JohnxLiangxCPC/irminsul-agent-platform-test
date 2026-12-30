import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { load } from "js-yaml";

const operations = {
  "/auth/login": ["get"],
  "/auth/callback": ["get"],
  "/auth/logout": ["post"],
  "/portal/v1/me": ["get"],
  "/portal/v1/agents": ["get"],
  "/portal/v1/favorites/{id}": ["delete", "put"],
  "/portal/v1/tasks": ["get", "post"],
  "/portal/v1/tasks/{ref}": ["get"],
  "/portal/v1/tasks/{ref}/cancel": ["post"],
};

export function checkContract(contract) {
  assert.deepEqual(contract.servers, [{ url: "/" }]);
  assert.deepEqual(Object.keys(contract.paths).sort(), Object.keys(operations).sort());
  for (const [path, methods] of Object.entries(operations)) {
    const item = contract.paths[path];
    assert.deepEqual(Object.keys(item).filter(k => k !== "parameters").sort(), methods);
    for (const method of methods) {
      const op = item[method];
      const refs = [...(item.parameters ?? []), ...(op.parameters ?? [])].map(p => p.$ref);
      if (method !== "get") assert.ok(refs.includes("#/components/parameters/Csrf"), path);
      if (method === "post" && path.startsWith("/portal/")) {
        assert.ok(refs.includes("#/components/parameters/Key"), path);
      }
    }
  }
  function checkLocal(value) {
    if (!value || typeof value !== "object") return;
    if (value !== contract) assert.ok(!("servers" in value), "Unexpected origin override");
    if ("$ref" in value) assert.match(value.$ref, /^#\/components\//);
    for (const child of Object.values(value)) checkLocal(child);
  }
  checkLocal(contract);
}

// Inspect inputs before tree shaking, including imports through shared packages.
const allowed = [
  "portal/src/", "packages/ui/", "packages/auth/", "packages/sdk/generated/portal/",
  "node_modules/preact/", "node_modules/lucide-preact/", "node_modules/@fontsource-variable/inter/",
];
export function checkPortal(inputs, assets) {
  for (const path of inputs) {
    assert.ok(allowed.some(prefix => path.startsWith(prefix)), "Unexpected Portal input: " + path);
  }
  for (const content of assets) {
    assert.doesNotMatch(content, /\/(?:api\/v1|admin|a2a|mcp)\b|@irminsul\/sdk\/studio|Irminsul Studio/i);
  }
}

if (import.meta.main) {
  checkContract(load(readFileSync(new URL("../spec/openapi/portal.yaml", import.meta.url), "utf8")));
}
