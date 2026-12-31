import { useState } from "preact/hooks";
import {
  ArrowRight,
  Braces,
  BookOpen,
  BrainCircuit,
  CheckCheck,
  CirclePlay,
  Sparkles,
  UserCheck,
  FileSearch,
  Workflow,
  Split,
  Timer,
  ClipboardCheck,
  Stamp,
  CornerUpLeft,
  GitBranch,
  GitFork,
  LayoutDashboard,
  ListOrdered,
  Plus,
  Wrench,
} from "lucide-preact";
import {
  decisions,
  destination,
  example,
  forward,
  kinds,
  layers,
  loopOf,
  node,
  title,
  validId,
  type Graph,
  type InspectorProps,
  type Kind,
  type PaletteKind,
} from "./model";

export const icons = {
  input: CirclePlay,
  model: BrainCircuit,
  skill: BookOpen,
  condition: GitBranch,
  switch: GitFork,
  aiDecision: Sparkles,
  humanReview: UserCheck,
  wait: Timer,
  humanApproval: ClipboardCheck,
  mcpWrite: Stamp,
  output: CheckCheck,
  map: Braces,
  mcpRead: Wrench,
  specialist: FileSearch,
  parallel: Split,
  subWorkflow: Workflow,
};
const short = (s: string, n: number) => (s.length > n ? s.slice(0, n - 1) + "…" : s);

function Diagram({
  graph: g,
  id,
  pick,
  wire,
}: {
  graph: Graph;
  id: string;
  pick: (k: string) => void;
  wire?: number;
}) {
  const rows = layers(g);
  const width = Math.max(550, ...rows.map((row) => row.length * 224 + 54));
  const pos = new Map<string, { x: number; y: number }>();
  rows.forEach((row, r) =>
    row.forEach((k, i) => pos.set(k, { x: width / 2 + (i - (row.length - 1) / 2) * 224, y: 57 + r * 100 })),
  );
  const height = rows.length * 100 + 16;
  const activeLoop = loopOf(g, id);
  const selected = g.nodes[id]!;
  const ruleEdges = decisions(selected);
  const links = Array.from(pos).flatMap(([k, from]) => {
    const n = g.nodes[k]!;
    const edges = decisions(n);
    return (
      edges.length
        ? edges.map(([text, edge]) => ({ target: destination(g, k, edge), back: "reenter" in edge, text }))
        : forward(n).map((target) => ({ target, back: false, text: "" }))
    ).flatMap(({ target, back, text }, idx) => {
      const to = target && pos.get(target);
      if (!to) return [];
      const direction = idx % 2 ? 1 : -1;
      const x = from.x + direction * 102,
        tx = to.x + direction * 102;
      const bend = direction === 1 ? width - 45 : 45;
      const path = back
        ? "M" +
          x +
          " " +
          from.y +
          " H" +
          (bend - direction * 14) +
          " q" +
          direction * 14 +
          " 0 " +
          direction * 14 +
          " -14 V" +
          (to.y + 14) +
          " q0 -14 " +
          -direction * 14 +
          " -14 H" +
          tx
        : "M" + from.x + " " + (from.y + 30) + " V" + (from.y + 50) + " H" + to.x + " V" + (to.y - 30);
      const label = back
        ? "↩︎ " +
          (g.nodes[k]?.kind === "switch" && n.kind === "switch" && n.rules[idx] && "range" in n.rules[idx].test
            ? n.rules[idx].test.range.min + "–" + n.rules[idx].test.range.max
            : short(text, 9))
        : "";
      return [
        <g key={k + ":" + idx}>
          <path
            d={path}
            class={back ? "wf-back" : "wf-line"}
            marker-end={back ? "url(#wf-turn)" : "url(#wf-arrow)"}
          />
          {back && (
            <g transform={"translate(" + bend + " " + (from.y - 46) + ")"}>
              <rect x="-37" y="-12" width="74" height="24" rx="7" fill="#def3e8" stroke="#99d4b8" />
              <text text-anchor="middle" y="4" fill="#11634a" font-size="12">
                {label}
              </text>
            </g>
          )}
          {!back && text && (
            <text x={to.x + 9} y={to.y - 36} font-size="12" fill="#3b6a60">
              {short(text, 12)}
            </text>
          )}
        </g>,
      ];
    });
  });
  return (
    <div class="wf-dots">
      <svg
        class="wf-diagram"
        role="group"
        aria-label="工作流程畫布"
        viewBox={"0 0 " + width + " " + height}
        width={width}
        height={height}
      >
        <defs>
          {["wf-arrow", "wf-turn"].map((name, i) => (
            <marker key={name} id={name} markerWidth="7" markerHeight="7" refX="6" refY="3.5" orient="auto">
              <path d="M0 0L7 3.5L0 7Z" fill={i ? "#148365" : "#738e87"} />
            </marker>
          ))}
        </defs>
        {Object.entries(g.loops ?? {})
          .sort(([, a], [, b]) => (b?.members.length ?? 0) - (a?.members.length ?? 0))
          .map(([key, loop]) => {
            const inset =
              loop &&
              Object.values(g.loops ?? {}).some(
                (other) => other !== loop && other?.members.includes(loop.entry),
              )
                ? 29
                : 13;
            const ys = loop?.members.flatMap((k) => (pos.has(k) ? [pos.get(k)!.y] : [])) ?? [];
            return ys.length ? (
              <rect
                key={key}
                x={inset}
                y={Math.min(...ys) - 44}
                rx="19"
                width={width - inset * 2}
                height={Math.max(...ys) - Math.min(...ys) + 88}
                class={loop === activeLoop ? "wf-region current" : "wf-region"}
              />
            ) : null;
          })}
        {links}
        {Array.from(pos).map(([k, { x, y }], i) => {
          const n = g.nodes[k]!,
            Icon = icons[n.kind];
          const target =
            wire !== undefined && activeLoop && loopOf(g, k) === activeLoop && y < pos.get(id)!.y;
          return (
            <g
              key={k}
              class={"wf-block " + n.kind + (k === id ? " active" : "") + (target ? " target" : "")}
              role="button"
              tabindex={0}
              aria-label={"節點 " + title(k)}
              aria-pressed={k === id}
              transform={"translate(" + x + " " + y + ")"}
              onClick={() => pick(k)}
              onKeyDown={(e) => {
                if (["Enter", " "].includes(e.key)) {
                  e.preventDefault();
                  pick(k);
                }
              }}
            >
              <title>
                {k} · {kinds[n.kind]}
              </title>
              <rect class="wf-box" rx="12" x="-102" y="-30" width="204" height="60" />
              <rect class="wf-glyph" x="-90" y="-18" width="36" height="36" rx="10" />
              <Icon x={-82} y={-10} width={20} height={20} />
              <text x="-43" y="-3" font-weight="650" fill="#16342d" font-size="15">
                {short(title(k), 10)}
              </text>
              <text x="-43" y="16" fill="#567469" font-size="12">
                {short(k, 10)} · {kinds[n.kind]}
              </text>
              <text text-anchor="end" x="89" y="-7" font-size="11" fill="#658278">
                {(i + 1).toString().padStart(2, "0")}
              </text>
            </g>
          );
        })}
      </svg>
      {wire !== undefined && <div class="wf-hint">選擇「{ruleEdges[wire]?.[0]}」要返回的上游節點</div>}
    </div>
  );
}

function Palette({ graph: g, id, change, close }: InspectorProps & { close: () => void }) {
  const [kind, setKind] = useState<PaletteKind>("model"),
    [name, setName] = useState("");
  const parent = g.nodes[id]!;
  const free = validId(name) && !Object.hasOwn(g.nodes, name);
  return (
    <div class="wf-add">
      <div class="wf-choices">
        {(Object.keys(kinds) as Kind[]).map((k) => {
          const Icon = icons[k];
          return (
            k !== "input" &&
            k !== "aiDecision" &&
            k !== "humanReview" &&
            k !== "humanApproval" &&
            k !== "specialist" &&
            k !== "mcpWrite" && (
              <button key={k} aria-pressed={kind === k} onClick={() => setKind(k)}>
                <Icon />
                {kinds[k]}
              </button>
            )
          );
        })}
      </div>
      <label>
        節點識別碼
        <input value={name} placeholder="例如 summary" onInput={(e) => setName(e.currentTarget.value)} />
      </label>
      <p>
        目前選取「{title(id)}」。
        {"next" in parent && kind !== "output" ? "新節點會插入下一步之前。" : "加入後請在分支設定連接新節點。"}
      </p>
      <button
        class="primary"
        disabled={!free}
        onClick={() => {
          change((graph, source) => {
            const next =
              "next" in source
                ? source.next
                : (Object.keys(graph.nodes).find((k) => graph.nodes[k]?.kind === "output") ?? "");
            graph.nodes[name] = node(kind, next);
            if ("next" in source && kind !== "output") {
              source.next = name;
              for (const loop of Object.values(graph.loops ?? {})) {
                if (loop?.members.includes(id)) loop.members.push(name);
              }
            }
          }, name);
          close();
        }}
      >
        加入節點
      </button>
    </div>
  );
}

export function Canvas(
  props: InspectorProps & { pick: (id: string) => void; wire?: number; stop: () => void },
) {
  const [list, setList] = useState(false),
    [adding, setAdding] = useState(false);
  const { graph: g, id, wire, pick } = props;
  return (
    <section class="wf-boxed wf-canvas">
      <div class="wf-strip">
        <div class="wf-segment">
          <button aria-pressed={!list} onClick={() => setList(false)}>
            <LayoutDashboard />
            畫布
          </button>
          <button aria-pressed={list} onClick={() => setList(true)}>
            <ListOrdered />
            步驟
          </button>
        </div>
        <button onClick={() => setAdding(!adding)} aria-expanded={adding}>
          <Plus />
          {adding ? "收起" : "新增節點"}
        </button>
      </div>
      {adding && <Palette {...props} close={() => setAdding(false)} />}
      {wire !== undefined && (
        <button class="wf-linking" onClick={props.stop}>
          <CornerUpLeft />
          選擇返回目標 · 取消連線
        </button>
      )}
      {list ? (
        <ol class="wf-list">
          {layers(g)
            .flat()
            .map((k) => {
              const n = g.nodes[k]!,
                Icon = icons[n.kind];
              return (
                <li key={k}>
                  <button aria-pressed={id === k} onClick={() => pick(k)}>
                    <Icon />
                    <span>
                      {title(k)} <small>{k}</small>
                      <small>
                        {decisions(n)
                          .map(([text, e]) => text + " → " + example(e, g, k))
                          .join(" · ") ||
                          forward(n).map(title).join("、") ||
                          "結束"}
                      </small>
                    </span>
                    <ArrowRight />
                  </button>
                </li>
              );
            })}
        </ol>
      ) : (
        <Diagram graph={g} id={id} pick={pick} wire={wire} />
      )}
      <div class="wf-foot">
        <span>{Object.keys(g.nodes).length} 個節點</span>
        <span>
          <CornerUpLeft />
          虛線代表返回
        </span>
        <span>{Object.keys(g.loops ?? {}).length} 個迴圈</span>
      </div>
    </section>
  );
}
