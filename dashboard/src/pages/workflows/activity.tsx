import { useEffect, useRef, useState } from "preact/hooks";
import { CircleStop, Play, RefreshCw, Search, X } from "lucide-preact";
import * as sdk from "@irminsul/sdk/studio";
import { Failure, uuid } from "../../api/studio";
import { Registration, registeredVersion } from "./registration";
import { Triggers } from "./triggers";
import { ScalarEdit, Select } from "./controls";
import { title, validId, type Field, type Scalar } from "./model";

type Preview = sdk.WorkflowPreview;
type Revision = sdk.WorkflowRevision;
type Scenario = sdk.TestWorkflowData["body"]["scenario"];
const phases = {
  queued: "等待受理",
  working: "執行中",
  succeeded: "已完成",
  failed: "執行失敗",
  review_required: "需人工檢視",
  cancelled: "已取消",
  rejected: "已拒絕",
  timed_out: "已逾時",
};
const reasons: Record<string, string> = {
  joined: "所有分支已合併",
  child_started: "子工作流已啟動",
  child_completed: "子工作流已完成",
  child_failed: "子工作流失敗",
  child_review: "子工作流需人工檢視",
  child_unavailable: "子工作流版本或授權失效",
  timer_started: "開始等待",
  timer_elapsed: "等待結束",
  approval_requested: "已送交人工核准",
  approved: "已核准目前草稿",
  approval_expired: "核准期限已過",
  rejected: "已拒絕本次草稿",
  authorization: "授權已失效",
  unresolved: "執行結果不明，請依操作識別碼核對，勿重送",
  human_review: "等待人工審查，尚未核准",
  ai_escalation: "AI 建議交由人工處理",
  no_improvement: "分數持續未改善",
  invalid_result: "回傳內容不符合結構",
  gateway_denied: "閘道拒絕",
  not_started: "確認未執行，可重試",
};
type TaskVersion = Pick<Preview, "candidate" | "workflow_name" | "workflow_revision" | "run_id">;

function checkTask(id: string, data: Preview, expected?: TaskVersion) {
  const { candidate, workflow_name, workflow_revision, run_id, approval } = data;
  if (
    data.task_id !== id || !uuid.test(candidate) || !workflow_name || !validId(workflow_name) ||
    !Number.isSafeInteger(workflow_revision) || workflow_revision < 1 ||
    !Object.hasOwn(phases, data.phase) || typeof data.stopping !== "boolean" ||
    (run_id != null && !uuid.test(run_id)) ||
    (expected && (candidate !== expected.candidate || workflow_name !== expected.workflow_name ||
      workflow_revision !== expected.workflow_revision || (expected.run_id && expected.run_id !== run_id))) ||
    (approval && (data.phase !== "working" || data.stopping || !run_id || approval.run_id !== run_id ||
      approval.version_id !== candidate || !uuid.test(approval.visit_id) ||
      !Number.isSafeInteger(approval.revision) || approval.revision < 1 ||
      !/^sha256:[0-9a-f]{64}$/.test(approval.action_digest) || !Number.isFinite(Date.parse(approval.expires_at))))
  ) throw new Failure(502);
  return { candidate, workflow_name, workflow_revision, run_id };
}

const pending = (view: Preview) => ["queued", "working"].includes(view.phase);
const request = { throwOnError: true } as const;
const scenes: [Scenario, string][] = [
  ["default", "一般 · 65 → 82 → 95"],
  ["pass", "首輪通過 · 95"],
  ["alternating", "交替返回 · 最多五輪"],
  ["stalled", "連續未改善"],
  ["retry", "讀取逾時後重試"],
  ["denied", "工具拒絕存取"],
  ["invalid", "無效的模型輸出"],
  ["specialist-denied", "專家 · 拒絕委派"],
  ["specialist-invalid", "專家 · 無效回覆"],
  ["specialist-unknown", "專家 · 遺失回執"],
  ["write-denied", "寫入 · 閘道拒絕"],
  ["write-unknown", "寫入 · 遺失回執"],
  ["ai-escalate", "AI · 請求人工處理"],
  ["ai-conflict", "AI · 建議與分數衝突"],
  ["ai-forged", "AI · 夾帶節點目標"],
  ["ai-unauthorized", "AI · 嘗試直接發佈"],
];

type Approval = NonNullable<Preview["approval"]>;
type Answer = sdk.DecideWorkflowData["body"];

function Review({
  approval: a,
  busy,
  respond,
}: {
  approval: Approval;
  busy: boolean;
  respond: (body: Answer) => void;
}) {
  const [note, setNote] = useState("");
  const size = new TextEncoder().encode(note).length;
  const { run_id, version_id, visit_id, revision, action_digest } = a;
  const decide = (decision: Answer["decision"]) =>
    respond({
      run_id,
      version_id,
      visit_id,
      revision,
      action_digest,
      decision,
      ...(decision === "return" ? { feedback: note } : {}),
    });
  const expired = Date.parse(a.expires_at) <= Date.now();
  return (
    <fieldset class="wf-review" disabled={busy || expired}>
      <h3>待核准草稿 · 修訂 {revision}</h3>
      <p>核准後會將下列內容寫入隔離的 sandbox.record_guide 一次。</p>
      <blockquote>{a.draft}</blockquote>
      <small>期限 {new Date(a.expires_at).toLocaleString()}</small>
      <small>動作摘要 {action_digest}</small>
      <details>
        <summary>核對版本與造訪</summary>
        <small>私有版本 {version_id}</small>
        <small>執行 {run_id}</small>
        <small>造訪 {visit_id}</small>
      </details>
      <label>
        退回意見
        <textarea
          rows={2}
          value={note}
          placeholder="退回時必填，請說明需要修訂之處"
          onInput={(e) => setNote(e.currentTarget.value)}
        />
      </label>
      <small>{size} / 512 位元組</small>
      <div class="wf-choices">
        <button class="primary" disabled={!!note} onClick={() => decide("approve")}>
          核准
        </button>
        <button disabled={!note.trim() || size > 512} onClick={() => decide("return")}>
          退回修訂
        </button>
        <button disabled={!!note} onClick={() => decide("reject")}>
          拒絕
        </button>
      </div>
      {expired && <p>已超過核准期限，請重新整理歷程。</p>}
    </fieldset>
  );
}

function History({ view }: { view: Preview }) {
  const activity = view.activity;
  if (!activity) return <p>等待執行紀錄。請確認私有工作節點已啟動。</p>;
  const { visits, limits, result } = activity;
  return (
    <>
      {result && (
        <dl class="wf-answer">
          {Object.entries(result).map(([key, value]) => (
            <div key={key}>
              <dt>{key}</dt>
              <dd>{String(value)}</dd>
            </div>
          ))}
        </dl>
      )}
      <p>
        檢查點 {activity.revision} · 剩餘 {Math.ceil(activity.remainingMs / 1000)} 秒
      </p>
      {visits.map((v, i) => {
        const prev = visits[i - 1],
          group = v.region ? "第 " + v.iteration + " 輪 · " + v.region : "一般步驟";
        return (
          <div key={v.revision} class="wf-visit">
            {(!prev || prev.region !== v.region || prev.iteration !== v.iteration) && <h3>{group}</h3>}
            <details>
              <summary>
                <span>
                  <b>{title(v.node)}</b> · {v.node}　{v.attempt ? "嘗試 " + v.attempt : "本機"}
                  {v.rule && <em>{v.rule}</em>}
                </span>
                <small>
                  {prev ? title(prev.node) : "開始"} → {title(v.node)} → {v.target ? title(v.target) : v.state}
                </small>
                <small>
                  檢查點 {v.revision} · {v.state}　{v.reason && (reasons[v.reason] ?? v.reason)}
                </small>
                <small>
                  剩餘 {limits.maxAttempts - v.attempts} 次 · {limits.maxTokens - v.tokens} Token ·{" "}
                  {limits.maxCostUnits - v.cost} 費用單位
                </small>
              </summary>
              {v.branches?.map((b) => (
                <div key={b.attemptId} class="wf-record">
                  <strong>
                    {b.name} · {b.gateway} · {b.outcome ?? "執行中"}
                  </strong>
                  <small>
                    {!b.outcome || b.outcome === "stopped" ? "預留" : "用量"} {b.tokens} Token · {b.cost}{" "}
                    費用單位
                  </small>
                  <small>操作 {b.operation}</small>
                  <small>嘗試 {b.attemptId}</small>
                  {b.receipt && <small>回執 {b.receipt}</small>}
                </div>
              ))}
              <dl>
                {[
                  ["造訪", v.visit],
                  ["操作", v.operation],
                  ["嘗試", v.attemptId],
                  ["閘道", v.gateway],
                  ["子任務", v.childTask],
                  ["專家版本", v.childVersion],
                  [v.childTask ? "專家執行識別碼" : "回執", v.receipt],
                  ["審批回覆", v.signal],
                  ["策略", v.strategy],
                  ["原因", v.reason],
                ].map(
                  ([k, value]) =>
                    value && (
                      <div key={k}>
                        <dt>{k}</dt>
                        <dd>{value}</dd>
                      </div>
                    ),
                )}
              </dl>
            </details>
          </div>
        );
      })}
      {activity.children?.map((child) => (
        <div key={child.run} class="wf-visit">
          <details>
            <summary>
              <b>
                第 {child.depth} 層子工作流 · {child.state}
              </b>
              <small>
                {child.attempts} 次 · {child.tokens} Token · {child.cost} 費用單位
              </small>
            </summary>
            <small>子執行 {child.run}</small>
            <small>固定版本 {child.version}</small>
            <small>父執行 {child.parent}</small>
            <small>父造訪 {child.parentVisit}</small>
            {child.visits.map((v) => (
              <div key={v.revision} class="wf-record">
                <strong>
                  {title(v.node)} · {v.region ? v.region + " 第 " + v.iteration + " 輪" : v.state}
                </strong>
                <small>
                  {v.reason === "return"
                    ? "返回 " + title(v.target ?? "")
                    : v.reason && (reasons[v.reason] ?? v.reason)}
                </small>
                <small>造訪 {v.visit}</small>
                <small>操作 {v.operation}</small>
                {v.receipt && <small>回執 {v.receipt}</small>}
                {v.branches?.map((b) => (
                  <small key={b.operation}>
                    {b.name} · {b.outcome ?? "執行中"} · {b.receipt ?? b.operation}
                  </small>
                ))}
              </div>
            ))}
          </details>
        </div>
      ))}
    </>
  );
}

function initial(k: string, f: Field): Scalar {
  if (f.type === "integer") return k === "number" ? 123 : f.min;
  if (f.type === "boolean") return true;
  if (f.type === "choice") return f.values[0];
  return k === "brief" ? "撰寫可復原的部署指南" : "";
}

export function Trial({
  rows,
  name,
  task,
  registered,
  loading,
  deny,
}: {
  rows: Revision[];
  name: string;
  task?: string;
  registered: boolean;
  loading: boolean;
  deny: () => void;
}) {
  // Only a clean, registered editor revision is selected automatically.
  const [choice, setChoice] = useState<Revision | null>();
  const [triggerBusy, setTriggerBusy] = useState(false);
  const head = choice === undefined ? (registered ? rows[0] : undefined) : choice ?? undefined;
  const enabled = !loading && !!head && registeredVersion(head, name);
  const graph = head?.document.spec,
    entry = graph?.nodes[graph.entry];
  const fields = entry?.kind === "input" ? entry.fields : {};
  const hasAI = Object.values(graph?.nodes ?? {}).some((n) => n?.kind === "aiDecision");
  const hasSpecialist = Object.values(graph?.nodes ?? {}).some((n) => n?.kind === "specialist");
  const hasWrite = Object.values(graph?.nodes ?? {}).some((n) => n?.kind === "mcpWrite");
  const hasRead = Object.values(graph?.nodes ?? {}).some((n) => n?.kind === "mcpRead");
  const forkReads = Object.values(graph?.nodes ?? {}).some(
    (n) => n?.kind === "parallel" && Object.values(n.branches).some((b) => b?.kind === "mcpRead"),
  );
  const [input, setInput] = useState<Record<string, Scalar>>({});
  const [scenario, setScenario] = useState<Scenario>("default");
  const [id, setId] = useState(task?.toLowerCase());
  const [lookup, setLookup] = useState("");
  const requested = lookup.trim().toLowerCase();
  const [view, setView] = useState<Preview>();
  const expected = useRef<TaskVersion | undefined>(undefined);
  const [historyError, setHistoryError] = useState("");
  const [busy, setBusy] = useState(false),
    [error, setError] = useState("");
  const operation = useRef({ body: "", key: "" }),
    generation = useRef(0);
  const [cycle, refresh] = useState(0);
  function choose(row?: Revision) {
    setChoice(row ?? null);
    setInput({});
    setScenario("default");
  }
  function follow(taskId?: string, target?: Revision) {
    generation.current++;
    setView(undefined);
    setError("");
    setLookup("");
    const next = taskId?.toLowerCase();
    const valid = next && uuid.test(next) ? next : undefined;
    expected.current = target?.candidate && valid
      ? { candidate: target.candidate, workflow_name: name, workflow_revision: target.revision }
      : undefined;
    setHistoryError(taskId && !valid ? "無法確認任務識別碼。" : "");
    setId(valid);
    refresh(c => c + 1);
    history.replaceState(null, "", "#workflows/" + name + (valid ? "/" + valid : ""));
  }
  function fail(e: unknown, submitting = false) {
    const status = e instanceof Failure ? e.status : 0;
    if (status === 401 || status === 403) {
      follow();
      return deny();
    }
    if (submitting) {
      setError(status === 422 ? "輸入不符合結構，請檢查欄位與長度。" : "無法送出測試，請檢查版本與連線。");
      return;
    }
    setView(undefined);
    if (status === 404 || status === 502) follow();
    setHistoryError(status === 404 ? "找不到可存取的任務。" : status === 502
      ? "無法確認任務與版本，請重新查詢。" : "無法更新歷程，請重新整理或關閉歷程。");
  }
  useEffect(() => {
    if (!id || busy) return;
    const current = ++generation.current;
    let timer: number | undefined;
    async function inspect(count: number) {
      try {
        if (!id || !uuid.test(id)) throw new Failure(404);
        const { data } = await sdk.inspectWorkflow({ ...request, path: { id } });
        if (current !== generation.current) return;
        expected.current = checkTask(id, data, expected.current);
        setView(data);
        setHistoryError("");
        if (pending(data)) {
          if (data.approval) timer = window.setTimeout(() => void inspect(0), 2000);
          else if (count < 60 || data.activity?.visits.at(-1)?.state === "waiting")
            timer = window.setTimeout(() => void inspect(count + 1), 300);
          else setHistoryError("已暫停更新。確認 workflow-runtime 已啟動後，請重新整理。");
        }
      } catch (e) {
        if (current === generation.current) fail(e);
      }
    }
    void inspect(0);
    return () => {
      generation.current++;
      clearTimeout(timer);
    };
  }, [id, busy, cycle]);

  const values = Object.fromEntries(Object.entries(fields).map(([k, f]) => [k, input[k] ?? initial(k, f!)]));
  async function run() {
    if (!enabled || !head?.candidate || busy) return;
    const body = {
      scenario,
      input: values,
    };
    const stamp = JSON.stringify([head.candidate, body]);
    if (operation.current.body !== stamp) operation.current = { body: stamp, key: crypto.randomUUID() };
    generation.current++;
    setBusy(true);
    setError("");
    try {
      const { data } = await sdk.testWorkflow({
        ...request,
        path: { id: head.candidate },
        body,
        headers: { "Idempotency-Key": operation.current.key },
      });
      operation.current.body = "";
      follow(data.task_id, head);
    } catch (e) {
      fail(e, true);
    } finally {
      setBusy(false);
    }
  }
  async function respond(body: Answer) {
    if (!id || busy || requested || view?.approval?.visit_id !== body.visit_id) return;
    generation.current++;
    setBusy(true);
    setError("");
    try {
      await sdk.decideWorkflow({
        ...request,
        path: { id },
        body,
        headers: { "Idempotency-Key": crypto.randomUUID() },
      });
      setView({ ...view, approval: undefined });
    } catch (e) {
      fail(e);
    } finally {
      setBusy(false);
    }
  }
  async function stop() {
    if (!id || busy || requested || !view || !pending(view) || view.stopping) return;
    generation.current++;
    setBusy(true);
    try {
      const { data } = await sdk.stopWorkflow({ ...request, path: { id } });
      expected.current = checkTask(id, data, expected.current);
      setView(data);
    } catch (e) {
      fail(e);
    } finally {
      setBusy(false);
    }
  }
  return (
    <div class="wf-split">
      <section class="card">
        <Registration name={name} rows={rows} selected={enabled ? head : undefined}
          disabled={loading || busy || triggerBusy} choose={choose} deny={deny} />
        <h2>測試輸入</h2>
        <p>使用隔離的模擬閘道，僅支援範例模型節點。請勿輸入機密。</p>
        {hasAI && <p>AI 只能提出建議。通過評分仍須人工審查，不會自動發佈。</p>}
        {hasSpecialist && <p>高風險分支會委派給隔離的 PR 審查代理。需有專案委派權限，測試不會發佈或留言。</p>}
        {hasRead && <p>PR 123 觸發高風險，124 觸發低風險。</p>}
        <fieldset disabled={!enabled || busy || triggerBusy || (!!view && pending(view)) || (!!id && !view)}>
          {Object.entries(fields).map(([k, f]) => {
            if (!f) return null;
            const value = input[k] ?? initial(k, f),
              set = (v: Scalar) => setInput({ ...input, [k]: v });
            return f.type === "choice" ? (
              <Select key={k} label={k} value={String(value)} options={f.values} set={set} />
            ) : (
              <ScalarEdit key={k} label={k} value={value} set={set} />
            );
          })}
          <Select
            label="測試情境"
            value={scenario}
            options={scenes
              .filter(([k]) =>
                k.startsWith("specialist-")
                  ? hasSpecialist
                  : k.startsWith("write-")
                    ? hasWrite
                    : k.startsWith("ai-")
                      ? hasAI
                      : k === "default" ||
                        k === "invalid" ||
                        (forkReads && k === "denied") ||
                        (hasRead
                          ? ["retry", "denied"].includes(k)
                          : !forkReads && !["retry", "denied"].includes(k)),
              )
              .map(([k, label]) => [k, k === "default" && (hasRead || forkReads) ? "一般" : label])}
            set={(v) => setScenario(v as Scenario)}
          />
          <button class="primary" onClick={run}>
            <Play />
            開始私有測試
          </button>
        </fieldset>
        {error && <p role="alert">{error}</p>}
        {enabled && head?.candidate && (
          <Triggers
            key={head.candidate}
            id={head.candidate}
            revision={head.revision}
            canCreate={registered && head.candidate === rows[0]?.candidate}
            lock={setTriggerBusy}
            input={values}
            follow={taskId => follow(taskId, head)}
            deny={deny}
            busy={busy}
          />
        )}
      </section>
      <section class="card wf-history">
        <div class="wf-inline">
          <h2>執行歷程</h2>
          {id && (
            <div class="wf-choices">
              <button aria-label="重新整理歷程" disabled={busy} onClick={() => refresh(c => c + 1)}>
                <RefreshCw />
              </button>
              <button aria-label="關閉歷程" title="關閉歷程，不會取消執行" disabled={busy} onClick={() => follow()}>
                <X />
              </button>
            </div>
          )}
        </div>
        <form class="wf-inline wf-lookup" onSubmit={e => {
          e.preventDefault();
          if (!busy && uuid.test(requested)) follow(requested);
        }}>
          <label>
            任務識別碼
            <input value={lookup} placeholder="貼上任務 UUID" autoComplete="off" spellcheck={false}
              disabled={busy} onInput={e => setLookup(e.currentTarget.value)}
              aria-invalid={!!requested && !uuid.test(requested)} />
          </label>
          <button disabled={busy || !uuid.test(requested)}><Search />開啟任務</button>
        </form>
        {requested && !uuid.test(requested) && <p>請輸入完整的 UUID，包含四個連字號。</p>}
        {historyError && <p role="alert">{historyError}</p>}
        {!id ? (
          !historyError && <p>開啟既有任務或送出測試後，這裡會依輪次顯示節點、嘗試與剩餘預算。</p>
        ) : (
          <>
            <small>任務 {id}</small>
            {!view && !historyError && <p role="status">正在讀取任務…</p>}
            {view && (
              <>
                <div class="wf-inline">
                  <strong role="status" data-phase={view.phase}>
                    {view.approval ? "等待人工核准" : phases[view.phase]}
                  </strong>
                  {pending(view) && (
                    <button disabled={busy || !!requested || view.stopping} onClick={stop}>
                      <CircleStop />
                      {view.stopping ? "取消中" : "取消執行"}
                    </button>
                  )}
                </div>
                <div class="wf-task-version">
                  <strong>{view.workflow_name}</strong>
                  <span>私有版本 v{view.workflow_revision}</span>
                  <small>{view.candidate}</small>
                </div>
                {enabled && head && view.candidate !== head.candidate && (
                  <p>此歷程屬於另一個版本。下一次測試將使用 {name} v{head.revision}。</p>
                )}
                {view.approval && (
                  <Review key={view.approval.visit_id} approval={view.approval} busy={busy || !!requested} respond={respond} />
                )}
                <History view={view} />
              </>
            )}
          </>
        )}
      </section>
    </div>
  );
}

function flatten(value: unknown, path = "", fields = new Map<string, string>()) {
  if (typeof value === "object" && value !== null) {
    for (const [key, v] of Object.entries(value)) flatten(v, path ? path + "." + key : key, fields);
    if (!Object.keys(value).length) fields.set(path, JSON.stringify(value));
  } else
    fields.set(
      path,
      typeof value === "string" && /^(true|false|-?[0-9]+)$/.test(value)
        ? JSON.stringify(value)
        : String(value),
    );
  return fields;
}

export function Compare({ rows }: { rows: Revision[] }) {
  const [head, prev] = rows;
  if (!prev) return <div class="card">儲存兩個版本後，可比較最近兩次變更。</div>;
  const a = flatten(prev.document.spec),
    b = flatten(head.document.spec);
  const changes = Array.from(new Set([...a.keys(), ...b.keys()])).filter((k) => a.get(k) !== b.get(k));
  return (
    <section class="card">
      <h2>
        版本比較 · v{prev.revision} → v{head.revision}
      </h2>
      <p>最近兩個已儲存版本 · {changes.length} 項差異</p>
      <div class="wf-pair">
        {[prev, head].map((v) => (
          <p key={v.revision}>
            <strong>v{v.revision}</strong>
            <br />
            <small>{v.digest}</small>
          </p>
        ))}
      </div>
      {changes.map((k) => (
        <div class="wf-diff" key={k}>
          <strong>{k}</strong>
          <div class="wf-pair">
            <del>{a.get(k) ?? "—"}</del>
            <ins>{b.get(k) ?? "—"}</ins>
          </div>
        </div>
      ))}
    </section>
  );
}
