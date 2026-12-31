import { useState } from "preact/hooks";
import { readWorkflow, type WorkflowRevision } from "@irminsul/sdk/studio";
import { paths, validId, type InspectorProps, type Node } from "./model";

type Child = Extract<Node, { kind: "subWorkflow" }>;

export function ChildWorkflow({ node, graph, id, change }: InspectorProps & { node: Child }) {
  const [name, setName] = useState("nested-guide");
  const [rows, setRows] = useState<WorkflowRevision[]>([]);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState("");
  async function load() {
    setBusy(true);
    setNotice("");
    setRows([]);
    try {
      const { data } = await readWorkflow({ path: { name }, throwOnError: true });
      const ready = data.filter((r) => r.candidate && r.state === "registered");
      setRows(ready);
      if (!ready.length) setNotice("最近兩次修訂中沒有已註冊版本。請先註冊子工作流。");
    } catch {
      setNotice("無法載入，請確認名稱和專案授權。");
    } finally {
      setBusy(false);
    }
  }
  function pin(row: WorkflowRevision) {
    const spec = row.document.spec;
    const start = spec.nodes[spec.entry];
    if (!row.candidate || start?.kind !== "input") return;
    const version = row.candidate;
    const options = paths(graph, id);
    change((_, n) => {
      if (n.kind !== "subWorkflow") return;
      n.digest = row.digest;
      n.version = version;
      n.fields = structuredClone(spec.output);
      n.input = Object.fromEntries(
        Object.keys(start.fields).map((k) => [
          k,
          n.input[k] ?? { from: options.find((path) => path.endsWith("." + k)) ?? "" },
        ]),
      );
    });
  }
  return (
    <section class="wf-group">
      <h3>固定私有版本</h3>
      <p>只能選用自己在同一專案註冊的唯讀流程。最多向下呼叫兩層，共用剩餘時間、次數及費用。</p>
      <label>
        子工作流名稱
        <input
          disabled={busy}
          value={name}
          onInput={(e) => {
            setName(e.currentTarget.value);
            setRows([]);
            setNotice("");
          }}
        />
      </label>
      <button disabled={busy || !validId(name)} onClick={load}>
        載入私有版本
      </button>
      {notice && <p role="status">{notice}</p>}
      {rows.map((row) => (
        <div class="wf-record" key={row.candidate}>
          <strong>
            {row.document.metadata.name} · v{row.revision}
          </strong>
          <p>輸出 {Object.keys(row.document.spec.output).join("、")}</p>
          <button disabled={row.candidate === node.version} onClick={() => pin(row)}>
            固定 v{row.revision}
          </button>
        </div>
      ))}
      {node.version && (
        <details class="wf-details">
          <summary>已固定版本 · {node.version.slice(0, 8)}</summary>
          <p>{node.version}</p>
          <p>{node.digest}</p>
          <p>輸出 {Object.keys(node.fields).join("、")}</p>
        </details>
      )}
    </section>
  );
}
