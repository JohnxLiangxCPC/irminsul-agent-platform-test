import { ShieldCheck, Trash2 } from "lucide-preact";
import { icons } from "./canvas";
import { FieldsEdit, Mapping, Num, Select } from "./controls";
import { Decision } from "./decision";
import { changeEdge, decisions, kinds, layers, title, type Graph, type InspectorProps } from "./model";

function drop(g: Graph, id: string, next: string) {
  delete g.nodes[id];
  g.gates = g.gates?.filter((k) => k !== id);
  for (const n of Object.values(g.nodes)) {
    if (!n) continue;
    if ("next" in n && n.next === id) n.next = next;
    decisions(n).forEach(([, e], i) => {
      if ("next" in e && e.next === id) changeEdge(n, i, next ? { next } : { outcome: "review_required" });
    });
  }
  for (const loop of Object.values(g.loops ?? {})) {
    if (!loop) continue;
    loop.members = loop.members.filter((k) => k !== id);
    for (const [k, edge] of Object.entries(loop.returns)) if (edge?.from === id) delete loop.returns[k];
  }
}

function Limits({ graph, change }: InspectorProps) {
  const caps = graph.limits ?? {};
  return (
    <details class="wf-details">
      <summary>流程預算</summary>
      <div class="wf-pair">
        <Num
          label="嘗試次數"
          value={caps.maxAttempts ?? 100}
          min={1}
          max={100}
          set={(maxAttempts) =>
            change((g) => {
              g.limits = { ...caps, maxAttempts };
            })
          }
        />
        <Num
          label="時間（秒）"
          value={caps.maxSeconds ?? 600}
          min={1}
          max={600}
          set={(maxSeconds) =>
            change((g) => {
              g.limits = { ...caps, maxSeconds };
            })
          }
        />
        <Num
          label="Token"
          value={caps.maxTokens ?? 100000}
          min={1}
          max={100000}
          set={(maxTokens) =>
            change((g) => {
              g.limits = { ...caps, maxTokens };
            })
          }
        />
        <Num
          label="費用單位"
          value={caps.maxCostUnits ?? 100000}
          min={1}
          max={100000}
          set={(maxCostUnits) =>
            change((g) => {
              g.limits = { ...caps, maxCostUnits };
            })
          }
        />
      </div>
    </details>
  );
}

export function Inspector(props: InspectorProps & { wire: (i: number) => void }) {
  const { graph: g, id, change } = props,
    n = g.nodes[id]!,
    Icon = icons[n.kind];
  const order = layers(g).flat(),
    gates = g.gates ?? [];
  const retry = ("retry" in n && n.retry) || { maxAttempts: 1, backoffMs: 1000 };
  const next = "next" in n ? n.next : "";
  return (
    <section aria-label="節點設定" class="wf-boxed wf-inspect">
      <div class="wf-strip">
        <div class="row">
          <span class="tile">
            <Icon />
          </span>
          <div>
            <h2>{title(id)}</h2>
            <small>
              {id} · {kinds[n.kind]}
            </small>
          </div>
        </div>
        {id !== g.entry && (
          <button
            class="wf-delete"
            aria-label="刪除節點"
            onClick={() => {
              if (confirm("刪除「" + title(id) + "」？請重新確認相關連線和欄位。"))
                change((graph) => drop(graph, id, next), g.entry);
            }}
          >
            <Trash2 />
          </button>
        )}
      </div>
      <div class="wf-fields">
        {n.kind === "input" && (
          <FieldsEdit
            label="輸入結構"
            fields={n.fields}
            edit={(fields) =>
              change((_, node) => {
                if (node.kind === "input") node.fields = fields;
              })
            }
          />
        )}
        {n.kind === "output" && (
          <FieldsEdit
            label="流程輸出結構"
            fields={g.output}
            edit={(fields) =>
              change((graph) => {
                graph.output = fields;
              })
            }
          />
        )}
        {n.kind === "model" && (
          <>
            <Select
              label="模型別名"
              value={n.alias}
              options={["review-fast"]}
              set={(v) =>
                change((_, node) => {
                  if (node.kind === "model") node.alias = v;
                })
              }
            />
            <label>
              模型指令
              <textarea
                rows={4}
                value={n.instructions}
                onInput={(e) => {
                  const v = e.currentTarget.value;
                  change((_, node) => {
                    if (node.kind === "model") node.instructions = v;
                  });
                }}
              />
            </label>
            <Num
              label="輸出 Token 上限"
              min={1}
              max={1024}
              value={n.maxOutputTokens ?? 512}
              set={(v) =>
                change((_, node) => {
                  if (node.kind === "model") node.maxOutputTokens = v;
                })
              }
            />
            <FieldsEdit
              label="模型輸出結構"
              fields={n.fields}
              edit={(fields) =>
                change((_, node) => {
                  if (node.kind === "model") node.fields = fields;
                })
              }
            />
          </>
        )}
        {n.kind === "mcpRead" && (
          <>
            <Select
              label="唯讀 MCP 工具"
              value={n.tool}
              options={[["github__read_pr", "engineering / github__read_pr"]]}
              set={(v) =>
                change((_, node) => {
                  if (node.kind === "mcpRead") node.tool = v;
                })
              }
            />
            <p>輸入 number · 正整數　輸出 text · 文字</p>
            <Num
              label="讀取位元組上限"
              min={1}
              max={32768}
              value={n.maxBytes ?? 32768}
              set={(v) =>
                change((_, node) => {
                  if (node.kind === "mcpRead") node.maxBytes = v;
                })
              }
            />
          </>
        )}
        {(n.kind === "mcpRead" || n.kind === "model") && (
          <details class="wf-details">
            <summary>重試政策 · 最多 {retry.maxAttempts} 次</summary>
            <Num
              label="嘗試次數上限"
              value={retry.maxAttempts}
              min={1}
              max={5}
              set={(maxAttempts) =>
                change((_, node) => {
                  if (node.kind === "mcpRead" || node.kind === "model") node.retry = { ...retry, maxAttempts };
                })
              }
            />
            <Num
              label="等待時間（毫秒）"
              value={retry.backoffMs}
              min={1}
              max={60000}
              set={(backoffMs) =>
                change((_, node) => {
                  if (node.kind === "mcpRead" || node.kind === "model") node.retry = { ...retry, backoffMs };
                })
              }
            />
          </details>
        )}
        {"input" in n && (
          <Mapping
            graph={g}
            id={id}
            input={n.input}
            edit={(input) =>
              change((_, node) => {
                if ("input" in node) node.input = input;
              })
            }
          />
        )}
        {"next" in n && (
          <Select
            label="下一步"
            value={n.next}
            empty="選擇節點"
            options={order.filter((k) => k !== id && k !== g.entry).map((k) => [k, title(k)])}
            set={(v) =>
              change((_, node) => {
                if ("next" in node) node.next = v;
              })
            }
          />
        )}
        {"source" in n && <Decision {...props} />}
        {n.kind !== "input" && n.kind !== "output" && (
          <label class="wf-required">
            <ShieldCheck />
            必要節點
            <input
              type="checkbox"
              checked={gates.includes(id)}
              onChange={() =>
                change((graph) => {
                  graph.gates = gates.includes(id) ? gates.filter((k) => k !== id) : [...gates, id];
                })
              }
            />
          </label>
        )}
        <Limits {...props} />
      </div>
    </section>
  );
}
