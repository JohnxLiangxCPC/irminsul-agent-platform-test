import { useEffect, useRef, useState } from "preact/hooks";
import { ArrowUpRight, Check, Clock3, Cpu, Fingerprint, ListTree, MessageSquareText, RefreshCw, ShieldX, Square, Wrench } from "lucide-preact";
import type { Activity, Run, Version } from "@irminsul/sdk/studio";
import { cancelRun, Failure, readRun } from "../api/studio";

const labels = {
  submitted: "排隊中", working: "執行中", cancel_requested: "正在取消",
  completed: "已完成", cancelled: "已取消", failed: "執行失敗", unknown: "結果待確認",
};
const active = (status: Run["status"]) => status === "submitted" || status === "working";

export function problem(error: unknown) {
  switch (error instanceof Failure && error.status) {
    case 401: case 403: return "沒有存取權限，請確認登入狀態與專案授權。";
    case 404: return "找不到可用的任務或預覽。請確認識別碼、核准狀態與有效期限。";
    case 409: return "尚未確認操作結果。請檢查部署進度或重新查詢任務。";
    case 502: return "無法核對閘道回應與版本，已停止顯示結果。";
    default: return "無法確認結果，請稍後重試。";
  }
}

function Evidence({ event }: { event: Activity }) {
  return <div class="evidence"><span>{event.reasonCode} · {event.outcome}</span>
    <code>Event ID {event.eventId}</code>
  </div>;
}

function Timeline({ run }: { run: Run }) {
  const events = run.activity;
  const steps = events.filter(e => e.kind === "model_intent" || e.kind === "read_intent");
  const last = events.at(-1)!;
  return <section class="card timeline">
    <div class="row"><ListTree/><h2>執行步驟</h2><small class="push">{steps.length} 個步驟</small></div>
    <ol>
      {steps.map(step => {
        const result = events.find(e => e.kind === "step_resolved" && e.step === step.step &&
          e.operationId === step.operationId);
        const read = step.kind === "read_intent";
        const ok = result?.outcome === "completed";
        return <li key={step.eventId}>
          <span class="node">{read ? <Wrench/> : <Cpu/>}</span>
          <details>
            <summary>{step.step}. {read ? "唯讀工具" : "模型呼叫"} · {read ? run.definition.readTool : run.definition.model}</summary>
            <code>Operation ID {step.operationId}</code>
            <Evidence event={step}/>
            {result && <Evidence event={result}/>}
          </details>
          <small>{read && "已允許唯讀 · "}{ok ? "已完成" : result ? result.reasonCode : "等待回應"}</small>
        </li>;
      })}
      {last.reasonCode === "tool_denied" && <li>
        <span class="node blocked"><ShieldX/></span><strong>未授權工具已拒絕</strong><p>此請求未送往工具閘道。</p>
      </li>}
    </ol>
    {!steps.length && <p>尚未呼叫模型或工具。</p>}
    <details class="events">
      <summary>任務事件與決策代碼</summary>
      {events.filter(e => e.step === null).map(e => <Evidence event={e} key={e.eventId}/>)}
    </details>
  </section>;
}

function References({ run }: { run: Run }) {
  const rows = [
    ["平台任務 ID", run.platformTaskId], ["Run ID", run.runId], ["提交操作 ID", run.operationId],
    ["固定版本 ID", run.versionId], ["版本摘要", run.definitionDigest],
  ];
  return <section class="card references">
    <div class="row"><Fingerprint/><h2>關聯識別碼</h2></div>
    {rows.map(([key, text]) => <div key={key}><small>{key}</small><code>{text}</code></div>)}
  </section>;
}

export function RunPanel({ id, pinned }: { id: string; pinned?: Version }) {
  const [run, setRun] = useState<Run>();
  const [error, setError] = useState("");
  const [warning, setWarning] = useState("");
  const [busy, setBusy] = useState(false);
  const [refresh, setRefresh] = useState(0);
  const generation = useRef(0);

  useEffect(() => {
    const current = ++generation.current;
    let timer: number;
    let polls = 0;
    const query = async () => {
      if (current !== generation.current) return;
      try {
        const data = await readRun(id);
        if (current !== generation.current) return;
        if (pinned && (data.versionId !== pinned.version_id || data.definitionDigest !== pinned.digest)) {
          throw new Failure(502);
        }
        const remaining = data.expiresAt * 1000 - Date.now();
        if (remaining <= 0) throw new Failure(404);
        setError("");
        setRun(data);
        if ((active(data.status) || data.status === "cancel_requested") && ++polls <= 60) {
          timer = window.setTimeout(query, Math.min(remaining, 1200));
        } else {
          timer = window.setTimeout(() => {
            setRun(undefined);
            setError("預覽已到期。");
          }, remaining);
        }
      } catch (err) {
        if (current !== generation.current) return;
        setRun(undefined);
        setError(problem(err));
      } finally {
        if (current === generation.current) setBusy(false);
      }
    };
    void query();
    return () => { ++generation.current; clearTimeout(timer); };
  }, [id, refresh, pinned]);

  async function cancel() {
    if (!run || busy) return;
    ++generation.current;
    setBusy(true);
    setWarning("");
    try {
      await cancelRun(run, crypto.randomUUID());
    } catch (err) {
      setWarning("取消結果尚未確認，已重新查詢任務。");
    } finally {
      setRefresh(n => n + 1);
    }
  }

  const reload = () => { setError(""); setWarning(""); setRefresh(n => n + 1); };
  if (!run) return <section class="card notice" role="status">
    {error ? <><p>{error}</p><button onClick={reload}><RefreshCw/>重新查詢</button></> : "正在核對任務…"}
  </section>;

  const success = run.status === "completed";
  const stopped = run.status === "failed" || run.status === "unknown";
  const result = <section class="card answer">
    <div class="row"><MessageSquareText/><h2>執行結果</h2>
      <span role="status" class={"badge push " + (success ? "compatible" : stopped ? "blocked" : "")}>
        {success ? <Check/> : <i/>}{labels[run.status]}
      </span>
    </div>
    <p class="subtitle">{run.definition.agent} · v{run.definition.version} · {run.definition.memory === "task" ? "單次任務記憶" : "工作階段記憶"}</p>
    <div class="response">{run.answer ?? (stopped ? "沒有可確認的答案，請查看執行步驟。" :
      run.status === "cancelled" ? "任務已停止。" : "等待 Agent Gateway 回傳最終結果。")}</div>
    <div class="row controls">
      <span class="badge draft"><Clock3/>{run.chargeStatus === "pending" ? "費用待結算" : "費用狀態未知"}</span>
      <button class="push" disabled={busy} onClick={reload}><RefreshCw/>更新</button>
      {active(run.status) && <button disabled={busy} onClick={cancel}><Square/>取消任務</button>}
      {pinned && <a href={"#runs/" + run.runId}>查看 Runs<ArrowUpRight/></a>}
    </div>
    {warning && <p role="alert">{warning}</p>}
  </section>;
  return <div class={pinned ? "stack" : "columns"}>
    <div class="stack">{result}<Timeline run={run}/></div>
    <References run={run}/>
  </div>;
}
