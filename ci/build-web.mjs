import assert from "node:assert/strict";
import { mkdir, readFile, readdir, writeFile } from "node:fs/promises";
import { basename, resolve } from "node:path";
import { build } from "esbuild";
import { checkPortal } from "./portal-boundary.mjs";

const app = process.argv[2];
assert.ok(app === "portal" || app === "dashboard");
process.chdir(resolve(import.meta.dirname, ".."));
const outdir = app + "/dist";
const { metafile, outputFiles } = await build({
  absWorkingDir: process.cwd(), tsconfig: "tsconfig.base.json",
  entryPoints: [app + "/src/app.tsx"], outdir,
  bundle: true, minify: true, target: "es2022", loader: { ".woff2": "dataurl" },
  metafile: true, write: false,
});
const files = new Map(outputFiles.map(file => [basename(file.path), file.text]));
assert.deepEqual([...files.keys()].sort(), ["app.css", "app.js"]);
files.set("index.html", await readFile(app + "/index.html", "utf8"));
const licenses = ["preact/LICENSE", "lucide-preact/LICENSE", "@fontsource-variable/inter/LICENSE",
  "@hey-api/openapi-ts/LICENSE.md"];
files.set("licenses.txt", (await Promise.all(licenses.map(
  name => readFile("node_modules/" + name, "utf8"),
))).join("\n"));

if (app === "portal") checkPortal(Object.keys(metafile.inputs), files.values());
await mkdir(outdir, { recursive: true });
for (const name of await readdir(outdir)) {
  assert.ok(files.has(name), "Unexpected file in " + outdir + "/" + name);
}
for (const [name, content] of files) await writeFile(outdir + "/" + name, content);
console.log(app, Object.keys(metafile.inputs).length, "inputs checked,", files.size, "files built");
