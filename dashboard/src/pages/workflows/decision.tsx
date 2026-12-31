import { useState } from "preact/hooks";
import { ArrowUp, CornerUpLeft, Plus, Route } from "lucide-preact";
import { Add, Num, Remove, ScalarEdit, Select } from "./controls";
import {
  connect,
  convertDecision,
  outcomes,
  destination,
  type Recommendation,
  decisions,
  example,
  field,
  layers,
  loopOf,
  matches,
  paths,
  title,
  type Context,
  type InspectorProps,
  type Loop,
  type Rule,
  type Scalar,
} from "./model";

type Props = InspectorProps & { wire: (index: number) => void };

function Region({ graph: g, id, change }: InspectorProps) {
  const loop = loopOf(g, id);
  const order = layers(g).flat();
  const options = order.filter(
    (k) => g.nodes[k]?.kind !== "input" && g.nodes[k]?.kind !== "output" && g.nodes[k]?.kind !== "humanReview",
  );
  if (!loop)
    return (
      <button
        onClick={() =>
          change((graph) => {
            const members = options.slice(0, options.indexOf(id) + 1);
            graph.loops ??= {};
            graph.loops["loop_" + id] = {
              entry: members[0],
              exit: order.find((k) => g.nodes[k]?.kind === "output") ?? "",
              members,
              returns: {},
              maxIterations: 5,
              maxStalled: 3,
              onLimit: "review_required",
              context: { mode: "feedback" },
            };
          })
        }
      >
        <Plus />
        設定返回迴圈
      </button>
    );
  const edit = (apply: (target: Loop) => void) => change((graph) => apply(loopOf(graph, id)!));
  const ctx = loop.context ?? { mode: "feedback" };
  const setContext = (next: Context) =>
    edit((r) => {
      r.context = next;
      if (next.mode === "reset")
        Object.values(r.returns).forEach((back) => {
          if (back) back.carry = {};
        });
    });
  return (
    <details class="wf-details">
      <summary>迴圈與返回內容 · {loop.maxIterations ?? 5} 輪</summary>
      <p>
        目前迴圈 · {Object.keys(g.loops ?? {}).find((k) => g.loops?.[k] === loop)}
        。只能返回同層節點，外層重跑時會重設內層計數。
      </p>
      <div class="wf-pair">
        <Select
          label="迴圈起點"
          value={loop.entry}
          options={options}
          set={(entry) =>
            edit((r) => {
              r.entry = entry;
            })
          }
        />
        <Select
          label="唯一出口"
          value={loop.exit}
          options={order.filter((k) => !loop.members.includes(k))}
          set={(exit) =>
            edit((r) => {
              r.exit = exit;
            })
          }
        />
      </div>
      <fieldset>
        <legend>範圍</legend>
        <div class="wf-choices">
          {options.map((k) => (
            <button
              key={k}
              disabled={k === id}
              aria-pressed={loop.members.includes(k)}
              onClick={() =>
                edit((r) => {
                  r.members = r.members.includes(k) ? r.members.filter((m) => m !== k) : [...r.members, k];
                })
              }
            >
              {title(k)}
            </button>
          ))}
        </div>
      </fieldset>
      <Select
        label="評分來源"
        value={loop.score ?? ""}
        empty="不計分"
        options={paths(g, id)}
        set={(v) =>
          edit((r) => {
            if (v) r.score = v;
            else delete r.score;
          })
        }
      />
      <div class="wf-pair">
        <Num
          label="總輪數上限"
          min={1}
          max={5}
          value={loop.maxIterations ?? 5}
          set={(v) =>
            edit((r) => {
              r.maxIterations = v;
            })
          }
        />
        <Num
          label="未改善上限"
          min={1}
          max={3}
          value={loop.maxStalled ?? 3}
          set={(v) =>
            edit((r) => {
              r.maxStalled = v;
            })
          }
        />
      </div>
      <p>達到上限時停止執行，標示為需人工檢視。</p>
      <Select
        label="返回內容"
        value={ctx.mode}
        options={[
          ["feedback", "最新草稿與意見"],
          ["reset", "重設，清除帶回欄位"],
          ["replace", "替換"],
          ["append", "累加歷史"],
          ["summarize", "模型摘要"],
        ]}
        set={(mode) =>
          setContext(
            mode === "append"
              ? { mode, maxBytes: 4096, maxEntries: 3, overflow: "drop_oldest" }
              : mode === "summarize"
                ? { mode, maxBytes: 512, alias: "review-fast", maxOutputTokens: 64 }
                : { mode: mode as "replace" | "reset" | "feedback" },
          )
        }
      />
      {ctx.mode === "append" && (
        <>
          <Num
            label="保留筆數"
            value={ctx.maxEntries}
            min={1}
            max={5}
            set={(maxEntries) => setContext({ ...ctx, maxEntries })}
          />
          <Select
            label="超出限制時"
            value={ctx.overflow}
            options={[
              ["drop_oldest", "移除最早一筆"],
              ["review_required", "停止並檢視"],
            ]}
            set={(v) => setContext({ ...ctx, overflow: v === "drop_oldest" ? v : "review_required" })}
          />
        </>
      )}
      {ctx.mode === "summarize" && (
        <>
          <p>摘要模型 · {ctx.alias}</p>
          <Num
            label="摘要輸出 Token"
            min={1}
            max={1024}
            value={ctx.maxOutputTokens}
            set={(maxOutputTokens) => setContext({ ...ctx, maxOutputTokens })}
          />
        </>
      )}
      {"maxBytes" in ctx && (
        <Num
          label="內容上限（位元組）"
          min={1}
          max={32768}
          value={ctx.maxBytes}
          set={(maxBytes) => setContext({ ...ctx, maxBytes })}
        />
      )}
      {ctx.mode !== "reset" &&
        Object.entries(loop.returns).map(
          ([key, back]) =>
            back &&
            back.from === id && (
              <div key={key} class="wf-record">
                <strong>
                  返回 {title(back.to)} · {key}
                </strong>
                {Object.entries(back.carry ?? {}).map(([name, source]) => (
                  <div class="wf-inline" key={name}>
                    <Select
                      label={name}
                      value={source ?? ""}
                      empty="指定要帶回的欄位"
                      options={paths(g, id)}
                      set={(v) =>
                        edit((r) => {
                          r.returns[key]!.carry![name] = v;
                        })
                      }
                    />
                    <Remove
                      name={name}
                      remove={() =>
                        edit((r) => {
                          delete r.returns[key]!.carry![name];
                        })
                      }
                    />
                  </div>
                ))}
                <Add
                  label="新增帶回欄位"
                  keys={Object.keys(back.carry ?? {})}
                  add={(name) =>
                    edit((r) => {
                      (r.returns[key]!.carry ??= {})[name] = "";
                    })
                  }
                />
              </div>
            ),
        )}
      <button
        onClick={() =>
          change((graph, n) => {
            decisions(n).forEach(([, edge], i) => {
              if ("reenter" in edge) connect(graph, id, i, "");
            });
            const key = Object.keys(graph.loops!).find((k) => graph.loops![k] === loopOf(graph, id))!;
            delete graph.loops![key];
          })
        }
      >
        移除迴圈
      </button>
    </details>
  );
}

const bands = { approve: "90–100", revise: "60–89", research: "0–59", escalate: "任意有效分數" };

function RecommendationEditor(props: Props) {
  const { graph: g, id, wire, change } = props;
  const [score, setScore] = useState(72);
  const [label, setLabel] = useState<Recommendation>("revise");
  const n = g.nodes[id];
  if (n?.kind !== "aiDecision") return null;
  const reviewId = n.source.split(".")[0],
    review = g.nodes[reviewId],
    loop = loopOf(g, id);
  const expected = score >= 90 ? "approve" : score >= 60 ? "revise" : "research";
  const valid =
    Number.isInteger(score) && score >= 0 && score <= 100 && (label === expected || label === "escalate");
  const allowed = layers(g)
    .flat()
    .filter(
      (key) =>
        key !== reviewId &&
        loop &&
        loopOf(g, key) === loop &&
        ["model", "skill"].includes(g.nodes[key]?.kind ?? ""),
    );
  return (
    <>
      <p>模型提出建議，流程依下方對應表選路。即使建議核准，也必須交由人工審查。</p>
      <div class="wf-record">
        <strong>
          {title(reviewId)} · {review?.kind === "model" ? review.alias : "尚未連接模型"}
        </strong>
        <p>評分來源　{n.source}</p>
        <small>
          decision · score（0–100 整數）
          <br />
          reason · feedback（各最多 512 位元組）
        </small>
      </div>
      <div class="wf-probe">
        <Num label="模擬分數" min={0} max={100} value={score} set={setScore} />
        <Select
          label="模擬建議"
          value={label}
          options={[...outcomes]}
          set={(v) => setLabel(v as Recommendation)}
        />
        <strong aria-live="polite">
          {valid ? example(n.routes[label], g, id) : "分數與建議不符，需人工檢視"}
        </strong>
      </div>
      <section class="wf-group">
        <h3>固定路由</h3>
        {outcomes.map((key, i) => {
          const e = n.routes[key];
          return (
            <div class={"wf-rule" + (valid && key === label ? " matched" : "")} key={key}>
              <div class="wf-inline">
                <strong>{key}</strong>
                <small>{bands[key]}</small>
              </div>
              {key === "research" || key === "revise" ? (
                <div class="wf-inline">
                  <Select
                    label={key + " 返回目標"}
                    value={destination(g, id, e) ?? ""}
                    options={allowed.map((k) => [k, title(k)])}
                    set={(to) => change((graph) => connect(graph, id, i, "return/" + to))}
                  />
                  <button aria-label={"連接返回 " + key} onClick={() => wire(i)}>
                    <CornerUpLeft />
                  </button>
                </div>
              ) : (
                <p>{example(e, g, id)}</p>
              )}
            </div>
          );
        })}
      </section>
      <Region {...props} />
    </>
  );
}

export function Decision(props: Props) {
  return props.graph.nodes[props.id]?.kind === "aiDecision" ? (
    <RecommendationEditor {...props} />
  ) : (
    <Rules {...props} />
  );
}

function Rules(props: Props) {
  const { graph: g, id, wire, change } = props;
  const n = g.nodes[id]!;
  if (n.kind !== "condition" && n.kind !== "switch") return null;
  const loop = loopOf(g, id),
    order = layers(g).flat(),
    refs = paths(g, id),
    src = field(g, n.source);
  const [probe, setProbe] = useState<Scalar>(n.kind === "condition" ? n.equals : 72);
  const upgrade = n.kind === "switch" && convertDecision(g, id);
  const edges = decisions(n);
  const chosen =
    n.kind === "condition"
      ? n.equals === probe
        ? n.then
        : n.otherwise
      : (n.rules.find((r) => matches(probe, r))?.action ?? n.default);
  const editRule = (index: number, apply: (r: Rule) => void) =>
    change((_, node) => {
      if (node.kind === "switch") apply(node.rules[index]);
    });
  const options: [string, string][] = [
    ...order.filter((k) => k !== id && k !== g.entry).map((k): [string, string] => [k, "前往 " + title(k)]),
    ...order
      .slice(0, order.indexOf(id))
      .filter((k) => loop && loopOf(g, k) === loop)
      .map((k): [string, string] => ["return/" + k, "返回 " + title(k)]),
  ];
  return (
    <>
      {upgrade && (
        <button
          onClick={() => {
            if (confirm("將審查模型的指令、輸出欄位和分流改為固定 AI 決策，並將結果出口改為人工審查。繼續嗎？"))
              change((graph) => Object.assign(graph, upgrade));
          }}
        >
          改用 AI 決策
        </button>
      )}
      <Select
        label="判斷欄位"
        value={n.source}
        options={refs}
        empty="選擇來源"
        set={(v) =>
          change((_, node) => {
            if ("source" in node) node.source = v;
            const f = field(g, v);
            const value =
              f?.type === "integer"
                ? f.min
                : f?.type === "boolean"
                  ? true
                  : f?.type === "choice"
                    ? f.values[0]
                    : "";
            if (node.kind === "condition") node.equals = value;
            setProbe(value);
          })
        }
      />
      {src && (
        <p>
          {src.type === "integer"
            ? "整數 · " + src.min + " 至 " + src.max
            : src.type === "choice"
              ? src.values.join(" / ")
              : src.type}
        </p>
      )}
      <div class="wf-probe">
        <Route />
        <ScalarEdit label="模擬輸入" value={probe} set={setProbe} />
        <strong aria-live="polite">{example(chosen, g, id)}</strong>
      </div>
      {n.kind === "condition" && (
        <ScalarEdit
          label="符合值"
          value={n.equals}
          set={(v) =>
            change((_, node) => {
              if (node.kind === "condition") node.equals = v;
            })
          }
        />
      )}
      <section class="wf-group">
        <h3>路由規則</h3>
        {edges.map(([name, e], i) => {
          const rule = n.kind === "switch" ? n.rules[i] : undefined;
          const range = rule && "range" in rule.test ? rule.test.range : null;
          const key =
            "reenter" in e ? "return/" + (loop?.returns[e.reenter]?.to ?? "") : "next" in e ? e.next : "";
          return (
            <div class={"wf-rule" + (e === chosen ? " matched" : "")} key={i}>
              <div class="wf-inline">
                <strong>
                  {i + 1} · {name}
                </strong>
                {rule && (
                  <div>
                    {i > 0 && (
                      <button
                        aria-label={"上移 " + name}
                        onClick={() =>
                          change((_, node) => {
                            if (node.kind === "switch") node.rules.splice(i - 1, 0, ...node.rules.splice(i, 1));
                          })
                        }
                      >
                        <ArrowUp />
                      </button>
                    )}
                    <Remove
                      name={name}
                      remove={() =>
                        change((graph, node) => {
                          if (node.kind === "switch") {
                            connect(graph, id, i, "");
                            node.rules.splice(i, 1);
                          }
                        })
                      }
                    />
                  </div>
                )}
              </div>
              {rule && (
                <div class="wf-pair">
                  {range ? (
                    <>
                      <Num
                        label={name + " 下限"}
                        value={range.min}
                        set={(min) =>
                          editRule(i, (r) => {
                            r.test = { range: { ...range, min } };
                          })
                        }
                      />
                      <Num
                        label={name + " 上限"}
                        value={range.max}
                        set={(max) =>
                          editRule(i, (r) => {
                            r.test = { range: { ...range, max } };
                          })
                        }
                      />
                    </>
                  ) : (
                    "equals" in rule.test && (
                      <ScalarEdit
                        label={name + " 符合值"}
                        value={rule.test.equals}
                        set={(equals) =>
                          editRule(i, (r) => {
                            r.test = { equals };
                          })
                        }
                      />
                    )
                  )}
                </div>
              )}
              <div class="wf-inline">
                <Select
                  label={name + " 目標"}
                  value={key}
                  empty="需人工檢視"
                  options={options}
                  set={(v) => change((graph) => connect(graph, id, i, v))}
                />
                {loop && (
                  <button title="在畫布上選擇返回目標" aria-label={"連接返回 " + name} onClick={() => wire(i)}>
                    <CornerUpLeft />
                  </button>
                )}
              </div>
            </div>
          );
        })}
        {n.kind === "switch" && (
          <Add
            label="新增規則"
            keys={n.rules.map((r) => r.id)}
            add={(name) =>
              change((_, node) => {
                if (node.kind === "switch")
                  node.rules.push({
                    id: name,
                    test: src?.type === "integer" ? { range: { min: 0, max: 1 } } : { equals: probe },
                    action: { outcome: "review_required" },
                  });
              })
            }
          />
        )}
      </section>
      <Region {...props} />
    </>
  );
}
