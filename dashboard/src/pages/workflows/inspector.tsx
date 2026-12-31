import { ChildWorkflow } from "./child";
import { Parallel } from "./parallel";
import { ShieldCheck, Trash2 } from "lucide-preact";
import type { SkillPin, Node } from "@irminsul/sdk/studio";
import { AgentSkills, useBindings } from "../agent-skills";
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

type SkillProps = InspectorProps & { pins: SkillPin[] };

function WorkflowSkill({ graph, change, pins, node }: SkillProps & { node: Extract<Node, { kind: "skill" }> }) {
  const choices = node.binding.name ? [node.binding] : [];
  const tools = Object.values(node.input).flatMap((binding) => {
    if (!binding || !("from" in binding) || !binding.from.endsWith(".text")) return [];
    const source = graph.nodes[binding.from.slice(0, -5)];
    return source?.kind === "mcpRead"
      ? [{ namespace: source.namespace, name: source.tool, effect: "read" as const }]
      : [];
  });
  const { entries } = useBindings(choices, tools);
  return (
    <AgentSkills
      workflow
      choices={choices}
      tools={tools}
      pins={pins}
      entries={entries}
      change={(next) =>
        change((_, n) => {
          if (n.kind === "skill") n.binding = next[0] ?? { name: "", version: "" };
        })
      }
    />
  );
}

export function Inspector(props: SkillProps & { wire: (i: number) => void }) {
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
        {n.kind === "wait" && (
          <Num
            label="等待秒數"
            min={1}
            max={600}
            value={n.seconds}
            set={(seconds) =>
              change((_, node) => {
                if (node.kind === "wait") node.seconds = seconds;
              })
            }
          />
        )}
        {n.kind === "humanApproval" && (
          <>
            <Num
              label="核准期限（秒）"
              min={1}
              max={600}
              value={n.timeoutSeconds}
              set={(seconds) =>
                change((_, node) => {
                  if (node.kind === "humanApproval") node.timeoutSeconds = seconds;
                })
              }
            />
            <p>核准僅適用於本次草稿。退回時會把意見交給撰寫節點並重新評分。拒絕或逾時將結束流程。</p>
          </>
        )}
        {n.kind === "subWorkflow" && <ChildWorkflow {...props} node={n} />}
        {n.kind === "parallel" && <Parallel {...props} node={n} />}
        {n.kind === "specialist" && (
          <>
            <h3>私有代理 · {n.agent}</h3>
            <small>固定版本 {n.version}</small>
            <p>
              高風險時透過 Agent Gateway 送出 PR
              編號與報告。僅可委派一層，使用流程剩餘額度。回覆不明時暫停，請依操作識別碼查核。
            </p>
          </>
        )}
        {n.kind === "mcpWrite" && (
          <p>僅在核准後將該版草稿記錄至 sandbox.record_guide。每個任務最多寫入一次，結果不明時須核對紀錄。</p>
        )}
        {n.kind === "humanReview" && <p>此節點只保留待審查的內容。流程在此暫停，沒有自動執行的下一步。</p>}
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
        {(n.kind === "model" || n.kind === "skill") && (
          <>
            <Select
              label="模型別名"
              value={n.alias}
              options={["review-fast"]}
              set={(v) =>
                change((_, node) => {
                  if (node.kind === "model" || node.kind === "skill") node.alias = v;
                })
              }
            />
            {n.kind === "model" ? (
              <>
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
                <button
                  onClick={() => {
                    if (confirm("改用 Skill 後會移除目前的模型指令。繼續嗎？"))
                      change((graph) => {
                        const { instructions, ...rest } = n;
                        graph.nodes[id] = { ...rest, kind: "skill", binding: { name: "", version: "" } };
                      });
                  }}
                >
                  使用 Skill 指令
                </button>
              </>
            ) : (
              <>
                <WorkflowSkill {...props} node={n} />
                <button
                  onClick={() => {
                    if (confirm("移除此節點的 Skill 綁定並改用模型指令？"))
                      change((graph) => {
                        const { binding, ...rest } = n;
                        graph.nodes[id] = { ...rest, kind: "model", instructions: "依照輸入整理重點。" };
                      });
                  }}
                >
                  改用模型指令
                </button>
              </>
            )}
            <Num
              label="輸出 Token 上限"
              min={1}
              max={1024}
              value={n.maxOutputTokens ?? 512}
              set={(v) =>
                change((_, node) => {
                  if (node.kind === "model" || node.kind === "skill") node.maxOutputTokens = v;
                })
              }
            />
            <FieldsEdit
              label="模型輸出結構"
              fields={n.fields}
              edit={(fields) =>
                change((_, node) => {
                  if (node.kind === "model" || node.kind === "skill") node.fields = fields;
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
        {(n.kind === "mcpRead" || n.kind === "model" || n.kind === "skill") && (
          <details class="wf-details">
            <summary>重試政策 · 最多 {retry.maxAttempts} 次</summary>
            <Num
              label="嘗試次數上限"
              value={retry.maxAttempts}
              min={1}
              max={5}
              set={(maxAttempts) =>
                change((_, node) => {
                  if (node.kind === "mcpRead" || node.kind === "model" || node.kind === "skill")
                    node.retry = { ...retry, maxAttempts };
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
                  if (node.kind === "mcpRead" || node.kind === "model" || node.kind === "skill")
                    node.retry = { ...retry, backoffMs };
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
        {n.kind !== "input" && n.kind !== "output" && n.kind !== "humanReview" && (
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
