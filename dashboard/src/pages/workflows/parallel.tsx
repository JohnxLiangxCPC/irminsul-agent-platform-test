import type { Branch } from "@irminsul/sdk/studio";
import { Add, FieldsEdit, Mapping, Num, Remove, Select } from "./controls";
import { sources, starter, type Fork, type InspectorProps } from "./model";

function example(kind: string): Branch {
  const gather = starter("parallel-pr").spec.nodes.gather as Fork;
  return gather.branches[kind === "model" ? "research" : "read"]!;
}

export function Parallel({ node, graph, id, change }: InspectorProps & { node: Fork }) {
  const edit = (apply: (next: Fork) => void) =>
    change((_, n) => {
      if (n.kind === "parallel") apply(n);
    });
  const names = Object.keys(node.branches),
    options = sources(node);
  const project = (key: string, source: string) =>
    edit((n) => {
      n.merge.fields[key] = source;
    });
  return (
    <section class="wf-group">
      <h3>平行分支 · {names.length} / 4</h3>
      <p>各分支只能使用上游欄位，共用整個流程的時間、次數與費用。任一分支失敗就停止整組。</p>
      {names.map((name) => {
        const b = node.branches[name]!;
        const set = (branch: Branch) =>
          edit((n) => {
            n.branches[name] = branch;
          });
        return (
          <details class="wf-details" key={name}>
            <summary>
              {name} · {b.kind === "model" ? "模型" : "唯讀工具"}
            </summary>
            <Select
              label={name + " 類型"}
              value={b.kind}
              options={[
                ["model", "模型"],
                ["mcpRead", "唯讀工具"],
              ]}
              set={(kind) => {
                if (confirm("切換類型會重設此分支的設定。繼續嗎？")) set(example(kind));
              }}
            />
            {b.kind === "model" ? (
              <>
                <Select
                  label="模型別名"
                  value={b.alias}
                  options={["review-fast"]}
                  set={(alias) => set({ ...b, alias })}
                />
                <label>
                  模型指令
                  <textarea
                    rows={3}
                    value={b.instructions}
                    onInput={(e) => set({ ...b, instructions: e.currentTarget.value })}
                  />
                </label>
                <Num
                  label="輸出 Token 上限"
                  value={b.maxOutputTokens ?? 512}
                  min={1}
                  max={1024}
                  set={(maxOutputTokens) => set({ ...b, maxOutputTokens })}
                />
                <FieldsEdit fields={b.fields} label="輸出結構" edit={(fields) => set({ ...b, fields })} />
              </>
            ) : (
              <>
                <Select
                  label="唯讀 MCP 工具"
                  value={b.tool}
                  options={[["github__read_pr", "engineering / github__read_pr"]]}
                  set={(tool) => set({ ...b, tool, namespace: "engineering" })}
                />
                <Num
                  label="讀取位元組上限"
                  value={b.maxBytes ?? 32768}
                  min={1}
                  max={32768}
                  set={(maxBytes) => set({ ...b, maxBytes })}
                />
              </>
            )}
            <Mapping input={b.input} graph={graph} id={id} edit={(input) => set({ ...b, input })} />
            {names.length > 2 && (
              <Remove
                name={"分支 " + name}
                remove={() =>
                  edit((n) => {
                    delete n.branches[name];
                    for (const [key, ref] of Object.entries(n.merge.fields))
                      if (ref?.startsWith(name + ".")) delete n.merge.fields[key];
                  })
                }
              />
            )}
          </details>
        );
      })}
      {names.length < 4 && (
        <Add
          label="新增分支"
          keys={names}
          add={(name) =>
            edit((n) => {
              n.branches[name] = example("mcpRead");
            })
          }
        />
      )}
      <h3>全部成功後合併</h3>
      <p>每個分支至少選一個欄位。指定的輸出名稱與來源固定，不受完成順序影響。</p>
      {Object.entries(node.merge.fields).map(([key, source]) => (
        <div key={key} class="wf-inline">
          <Select
            label={key + " 來源"}
            value={source ?? ""}
            options={options}
            empty="請選擇分支欄位"
            set={(v) => project(key, v)}
          />
          <Remove
            name={"合併欄位 " + key}
            remove={() =>
              edit((n) => {
                delete n.merge.fields[key];
              })
            }
          />
        </div>
      ))}
      <Add label="新增合併欄位" keys={Object.keys(node.merge.fields)} add={(key) => project(key, "")} />
    </section>
  );
}
