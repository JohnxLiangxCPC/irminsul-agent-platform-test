import type {
  Workflow,
  Node,
  Field,
  Fields,
  Edge,
  Loop,
  Scalar,
  Rule,
  Context,
  Binding,
} from "@irminsul/sdk/studio";
import approvalGuide from "../../../../spec/fixtures/workflows/approval-guide.json";
import aiGuide from "../../../../spec/fixtures/workflows/ai-guide.json";
import guide from "../../../../spec/fixtures/workflows/revise-guide.json";
import nested from "../../../../spec/fixtures/workflows/nested-guide.json";
import parallel from "../../../../spec/fixtures/workflows/parallel-pr.json";
import specialist from "../../../../spec/fixtures/workflows/pr-specialist.json";
import pr from "../../../../spec/fixtures/workflows/pr-risk.json";

export type { Workflow, Node, Field, Fields, Edge, Loop, Scalar, Rule, Context, Binding };
export type Graph = Workflow["spec"];
export type Kind = Node["kind"];
export type Change = (apply: (graph: Graph, selected: Node) => void, select?: string) => void;
export type InspectorProps = { graph: Graph; id: string; change: Change };
export const kinds: Record<Kind, string> = {
  input: "輸入",
  model: "模型",
  skill: "Skill",
  mcpRead: "唯讀工具",
  parallel: "平行分支",
  subWorkflow: "子工作流",
  specialist: "專家代理",
  map: "欄位對應",
  condition: "條件",
  switch: "分流",
  aiDecision: "AI 決策",
  humanReview: "人工審查",
  wait: "等待",
  humanApproval: "人工核准",
  mcpWrite: "測試寫入",
  output: "輸出",
};
export const titles: Record<string, string> = {
  start: "接收輸入",
  gather: "彙整審查資料",
  delegate: "執行子工作流",
  verify: "檢查發布準備",
  release: "發布條件判斷",
  research: "研究需求",
  writer: "撰寫草稿",
  review: "審查與評分",
  route: "分數路由",
  read: "讀取變更",
  risk: "分析風險",
  check: "風險判斷",
  manual: "交由人工審查",
  specialist: "委派專家",
  reviewed: "回傳專家報告",
  low: "整理報告",
  done: "回傳結果",
  approval: "送交人工審查",
  pause: "等待計時",
  post: "記錄核准稿",
};
export const title = (id: string) => (Object.hasOwn(titles, id) ? titles[id] : id);
export const validId = (s: string) =>
  /^[a-z][a-zA-Z0-9_-]{0,63}$/.test(s) &&
  !["constructor", "prototype", "toString", "valueOf", "hasOwnProperty"].includes(s);
export function starter(name: string, source = name) {
  const doc = starterDocument(source);
  doc.metadata.name = name;
  return doc;
}

function starterDocument(name: string) {
  if (name === "nested-guide") return structuredClone(nested) as Workflow;
  if (name === "guide-parent") {
    const parent = structuredClone(nested) as Workflow;
    parent.spec = {
      entry: "start",
      output: parent.spec.output,
      nodes: {
        start: { kind: "input", fields: { brief: { type: "text", maxBytes: 1024 } }, next: "delegate" },
        delegate: node("subWorkflow", "done"),
        done: { kind: "output", input: { draft: { from: "delegate.draft" } } },
      },
    };
    return parent;
  }
  if (name === "parallel-pr") return structuredClone(parallel) as Workflow;
  return structuredClone(
    name === "pr-specialist"
      ? specialist
      : name === "approval-guide"
        ? approvalGuide
        : name === "pr-risk"
          ? pr
          : name === "ai-guide"
            ? aiGuide
            : name === "revise-guide"
              ? guide
              : {
                  apiVersion: guide.apiVersion,
                  kind: "Workflow",
                  metadata: { name },
                  spec: {
                    entry: "start",
                    output: { text: { type: "text", maxBytes: 1024 } },
                    nodes: {
                      start: {
                        kind: "input",
                        fields: { text: { type: "text", maxBytes: 1024 } },
                        next: "done",
                      },
                      done: { kind: "output", input: { text: { from: "start.text" } } },
                    },
                  },
                },
  ) as Workflow;
}

export const outcomes = ["approve", "revise", "research", "escalate"] as const;
export type Recommendation = (typeof outcomes)[number];
export function decisions(n: Node): [string, Edge][] {
  if (n.kind === "humanApproval")
    return [
      ["核准", { next: n.next }],
      ["退回", n.onReturn],
    ];
  if (n.kind === "aiDecision") return outcomes.map((key) => [key, n.routes[key]]);
  if (n.kind === "condition")
    return [
      ["符合", n.then],
      ["其他", n.otherwise],
    ];
  if (n.kind === "switch")
    return [...n.rules.map(({ id, action }): [string, Edge] => [id, action]), ["預設", n.default]];
  return [];
}
export function forward(n: Node) {
  return "next" in n ? [n.next] : decisions(n).flatMap(([, edge]) => ("next" in edge ? [edge.next] : []));
}
export function loopOf(g: Graph, id: string) {
  return Object.values(g.loops ?? {})
    .filter((loop): loop is Loop => !!loop && loop.members.includes(id))
    .sort((a, b) => a.members.length - b.members.length)
    .at(0);
}
export function destination(g: Graph, id: string, e: Edge) {
  if ("next" in e) return e.next;
  if ("reenter" in e) return loopOf(g, id)?.returns[e.reenter]?.to;
}
export function layers(g: Graph) {
  const ids = Object.keys(g.nodes);
  const parents = new Map(ids.map((id) => [id, ids.filter((p) => forward(g.nodes[p]!).includes(id))]));
  const done = new Set<string>(),
    rows: string[][] = [];
  while (done.size < ids.length) {
    let row = ids.filter((id) => !done.has(id) && parents.get(id)!.every((p) => done.has(p)));
    // An unfinished graph can contain cycles. It must still be editable.
    if (!row.length) row = [ids.find((id) => !done.has(id))!];
    rows.push(row);
    row.forEach((id) => done.add(id));
  }
  return rows;
}
export function outputs(n: Node): string[] {
  if ("fields" in n) return Object.keys(n.fields);
  if (n.kind === "mcpRead") return ["text"];
  if (n.kind === "parallel") return Object.keys(n.merge.fields);
  if (n.kind === "specialist") return ["report"];
  if (n.kind === "mcpWrite") return ["status"];
  if (n.kind === "map" || n.kind === "humanApproval") return Object.keys(n.input);
  return [];
}
export function paths(g: Graph, id: string) {
  const order = layers(g).flat();
  return order.slice(0, order.indexOf(id)).flatMap((k) => outputs(g.nodes[k]!).map((f) => k + "." + f));
}
export function field(g: Graph, ref: string): Field | undefined {
  const [id, key] = ref.split(".");
  const n = g.nodes[id];
  return n && "fields" in n ? n.fields[key] : undefined;
}
// A reviewed model, decision and human gate form one unit. Start with the
// AI template or convert the three score bands in a compatible Switch.
export type PaletteKind = Exclude<
  Kind,
  "input" | "aiDecision" | "humanReview" | "humanApproval" | "mcpWrite" | "specialist"
>;
export function convertDecision(g: Graph, id: string): Graph | undefined {
  const copy = structuredClone(g);
  const n = copy.nodes[id],
    loop = loopOf(copy, id);
  if (
    n?.kind !== "switch" ||
    n.rules.length !== 3 ||
    !("outcome" in n.default) ||
    !loop ||
    loop.score !== n.source ||
    !n.source.endsWith(".score")
  )
    return;
  const review = copy.nodes[n.source.split(".")[0]];
  const band = (min: number, max: number) =>
    n.rules.find(({ test }) => "range" in test && test.range.min === min && test.range.max === max)?.action;
  const high = band(90, 100),
    revise = band(60, 89),
    research = band(0, 59);
  if (
    review?.kind !== "model" ||
    review.next !== id ||
    !high ||
    !("next" in high) ||
    high.next !== loop.exit ||
    !revise ||
    !("reenter" in revise) ||
    !research ||
    !("reenter" in research)
  )
    return;
  const exit = copy.nodes[loop.exit];
  if (
    exit?.kind !== "output" ||
    Object.hasOwn(copy.nodes, "approval") ||
    Object.entries(copy.nodes).some(
      ([key, other]) => key !== id && other && forward(other).includes(loop.exit),
    )
  )
    return;
  const template = (aiGuide as Workflow).spec.nodes.review;
  if (template?.kind !== "model") return;
  review.fields = structuredClone(template.fields);
  review.instructions = template.instructions;
  copy.nodes[id] = {
    kind: "aiDecision",
    source: n.source,
    routes: { approve: { next: "approval" }, revise, research, escalate: n.default },
  };
  delete copy.nodes[loop.exit];
  loop.exit = "approval";
  copy.nodes.approval = { kind: "humanReview", input: exit.input };
  return copy;
}
export function node(kind: PaletteKind, next: string): Node {
  const input = { text: { from: "start.text" } };
  switch (kind) {
    case "subWorkflow":
      return {
        kind,
        version: "",
        digest: "",
        input: { brief: { from: "start.brief" } },
        fields: { draft: { type: "text", maxBytes: 4096 } },
        next,
      };
    case "parallel":
      return { ...structuredClone(parallel.spec.nodes.gather), next } as Node;
    case "wait":
      return { kind, seconds: 1, next };
    case "map":
      return { kind, input, next };
    case "output":
      return { kind, input };
    case "skill":
      return {
        kind,
        input,
        next,
        alias: "review-fast",
        binding: { name: "", version: "" },
        fields: { text: { type: "text", maxBytes: 1024 } },
      };
    case "model":
      return {
        kind,
        input,
        next,
        alias: "review-fast",
        instructions: "依照輸入整理重點。",
        fields: { text: { type: "text", maxBytes: 1024 } },
      };
    case "mcpRead":
      return {
        kind,
        next,
        namespace: "engineering",
        tool: "github__read_pr",
        input: { number: { from: "start.number" } },
      };
    case "condition":
      return { kind, source: "", equals: true, then: { next }, otherwise: { outcome: "review_required" } };
    case "switch":
      return {
        kind,
        source: "",
        rules: [{ id: "pass", test: { range: { min: 90, max: 100 } }, action: { next } }],
        default: { outcome: "review_required" },
      };
  }
}
export function changeEdge(n: Node, index: number, edge: Edge) {
  if (n.kind === "aiDecision") n.routes[outcomes[index]] = edge;
  if (n.kind === "condition") {
    if (index === 0) n.then = edge;
    else n.otherwise = edge;
  }
  if (n.kind === "switch") {
    if (n.rules[index]) n.rules[index].action = edge;
    else n.default = edge;
  }
}
export function connect(g: Graph, id: string, index: number, value: string) {
  const n = g.nodes[id]!;
  const old = decisions(n)[index][1];
  const region = loopOf(g, id);
  if (value.startsWith("return/") && region) {
    const to = value.slice(7);
    let seq = 1;
    while (Object.hasOwn(region.returns, "back_" + seq)) seq++;
    const key = "reenter" in old ? old.reenter : "back_" + seq;
    const prior = region.returns[key];
    region.returns[key] = { from: id, to, carry: prior?.carry ?? {} };
    changeEdge(n, index, { reenter: key });
  } else {
    if ("reenter" in old && region) delete region.returns[old.reenter];
    changeEdge(n, index, value ? { next: value } : { outcome: "review_required" });
  }
}
export const matches = (value: Scalar, r: Rule) =>
  "equals" in r.test
    ? r.test.equals === value
    : typeof value === "number" && value >= r.test.range.min && value <= r.test.range.max;
export function example(e: Edge, g: Graph, id: string) {
  if ("outcome" in e) return "需人工檢視";
  const target = destination(g, id, e);
  if (target && g.nodes[target]?.kind === "humanReview") return "送交人工審查";
  return ("reenter" in e ? "返回 " : "前往 ") + (target ? title(target) : "未連接");
}
export type Fork = Extract<Node, { kind: "parallel" }>;
export function sources(n: Fork) {
  return Object.entries(n.branches).flatMap(([name, b]) =>
    (b?.kind === "model" ? Object.keys(b.fields) : ["text"]).map((key) => name + "." + key),
  );
}
export function problem(g: Graph): string | undefined {
  const versions = new Map<string, string>();
  for (const [id, n] of Object.entries(g.nodes)) {
    if (!n) continue;
    const label = title(id) + " · ";
    if (n.kind === "humanApproval" || n.kind === "wait") {
      const seconds = n.kind === "wait" ? n.seconds : n.timeoutSeconds;
      if (!Number.isInteger(seconds) || seconds < 1 || seconds > 600) return label + "請輸入 1 到 600 秒";
      if (
        n.kind === "humanApproval" &&
        (g.nodes[n.next]?.kind !== "mcpWrite" || (loopOf(g, id)?.context?.mode ?? "feedback") !== "feedback")
      )
        return label + "核准後僅可寫入測試目標，退回需使用回饋模式";
    }
    if (n.kind === "subWorkflow" && (!n.version || !n.digest)) return label + "請先選擇已註冊的私有版本";
    if (n.kind === "parallel") {
      const names = Object.keys(n.branches),
        refs = paths(g, id),
        merged = Object.values(n.merge.fields);
      if (names.length < 2 || names.length > 4) return label + "請設定 2 至 4 個分支";
      for (const [name, b] of Object.entries(n.branches)) {
        if (!b || Object.values(b.input).some((v) => !v || ("from" in v && !refs.includes(v.from))))
          return label + name + " 請指定有效的上游欄位";
        if (!merged.some((v) => v?.startsWith(name + "."))) return label + "請合併 " + name + " 的輸出";
      }
      const valid = sources(n);
      if (merged.some((v) => !v || !valid.includes(v))) return label + "請選擇有效的合併來源";
    }
    if (n.kind === "skill") {
      const { name, version } = n.binding;
      if (!name || !version) return label + "請選擇已核准的 Skill 版本";
      if (versions.has(name) && versions.get(name) !== version)
        return label + "同一流程必須使用相同的 " + name + " 版本";
      versions.set(name, version);
    }
    if (forward(n).some((k) => !Object.hasOwn(g.nodes, k))) return label + "請連接所有分支";
    if (
      "input" in n &&
      Object.values(n.input).some((v) => !v || ("from" in v && !paths(g, id).includes(v.from)))
    )
      return label + "請指定有效的上游欄位";
    if ("source" in n && !paths(g, id).includes(n.source)) return label + "請選擇判斷欄位";
    if (n.kind === "aiDecision") {
      const { approve, revise, research, escalate } = n.routes;
      const scorer = g.nodes[n.source.split(".")[0]],
        loop = loopOf(g, id);
      if (
        scorer?.kind !== "model" ||
        scorer.next !== id ||
        loop?.score !== n.source ||
        !n.source.endsWith(".score") ||
        !scorer.fields.decision ||
        !scorer.fields.reason ||
        !scorer.fields.feedback
      )
        return label + "請直接連接含決策、分數、理由與回饋的審查模型";
      if (
        !("next" in approve) ||
        !["humanReview", "humanApproval"].includes(g.nodes[approve.next]?.kind ?? "") ||
        !("outcome" in escalate)
      )
        return label + "核准建議必須送交人工審查，升級處理必須暫停";
      if (!("reenter" in revise) || !("reenter" in research)) return label + "請指定修訂和研究的返回節點";
      const writer = destination(g, id, revise),
        first = destination(g, id, research),
        order = layers(g).flat();
      if (
        !writer ||
        !first ||
        order.indexOf(first) >= order.indexOf(writer) ||
        writer === n.source.split(".")[0]
      )
        return label + "研究節點必須在撰寫之前，且兩者都要早於審查";
    }
    if (n.kind === "switch") {
      if (!n.rules.length) return label + "至少需要一條分流規則";
      for (const [i, rule] of n.rules.entries()) {
        const prior = n.rules.slice(0, i);
        if ("range" in rule.test) {
          const { min, max } = rule.test.range;
          if (min > max) return label + "分數下限不能大於上限";
          if (
            prior.some((r) =>
              "range" in r.test
                ? r.test.range.min <= max && r.test.range.max >= min
                : matches(r.test.equals, rule),
            )
          )
            return label + "分數範圍重疊";
        } else {
          const value = rule.test.equals;
          if (prior.some((r) => matches(value, r))) return label + "條件重複";
        }
      }
    }
    for (const [, e] of decisions(n)) {
      if (!("reenter" in e)) continue;
      const loop = loopOf(g, id),
        back = loop?.returns[e.reenter];
      if (!back || !loop || loopOf(g, back.to) !== loop || !Object.hasOwn(g.nodes, back.to))
        return label + "返回目標必須位於迴圈內";
      if (
        loop.context?.mode !== "reset" &&
        (!Object.keys(back.carry ?? {}).length ||
          Object.values(back.carry ?? {}).some((v) => !v || !paths(g, id).includes(v)))
      )
        return label + "請指定要帶回的欄位";
    }
  }
  return undefined;
}
export const diagnostics: Record<string, string> = {
  "invalid AI decision contract or review gate": "請確認審查輸出結構、四條決策路由及人工審查出口。",
  "invalid or unavailable child workflow": "請確認子工作流的固定版本、欄位、授權與呼叫深度。",
  "invalid parallel branch or merge": "請檢查分支欄位，並為每個分支指定合併來源。",
  "invalid workflow document": "請檢查節點名稱、必要欄位、結構與數值上限。",
  "inline credentials and URLs are prohibited": "內容不能含有憑證或網址。",
  "forward graph must be connected, acyclic and have an output": "請接通所有節點，循環須使用明確的返回線。",
  "missing or incompatible field binding": "請確認欄位存在、型別相符，且每條路徑都能取得來源。",
  "ambiguous, unreachable or invalid decision rule": "請檢查規則是否重疊、超出範圍或無法命中。",
  "invalid loop boundary, exit or return": "請檢查迴圈起點、出口與返回目標，返回後必須重新評分。",
  "required gate missing or bypassed": "必要節點遺失，或部分路徑略過必要節點。",
  "invalid context mapping or limit": "返回欄位或歷史上限不正確。",
  "invalid or unavailable Skill release": "Skill 版本無法驗證，請確認版本仍有效且有權使用。",
  "Skill requires a mapped read tool": "請將 Skill 要求的唯讀工具結果直接對應至節點輸入。",
  "no eligible model": "模型未授權或超過輸出限制。",
  "no eligible read tool": "找不到已授權的唯讀工具。",
  "tool input or schema pin mismatch": "工具輸入與核准的結構不相符。",
  "invalid or exhausted budget": "請檢查步驟、時間、用量與費用上限。",
};
