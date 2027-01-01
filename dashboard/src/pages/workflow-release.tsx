import { useEffect, useState } from "preact/hooks";
import { ArrowLeft, Clock3, Layers3, ShieldCheck } from "lucide-preact";
import { approveWorkflowRelease, Failure, reviewWorkflowRelease, uuid,
  type WorkflowReleasePin, type WorkflowReleaseReview } from "../api/studio";

function problem(code: number) {
  if (code === 401 || code === 403) return "請確認發布者角色、沙盒與目標連線權限，以及核准期限。";
  if (code === 404) return "找不到合格版本。請確認已啟用模擬發布，並由其他作者完成預設情境的私有測試。";
  if (code === 409) return "發布條件已變更或回滾來源不符。請重新核對版本與工作 ID。";
  return "無法核對發布資料，請稍後重試。";
}

function Pin({ title, pin }: { title: string; pin: WorkflowReleasePin }) {
  return <section class="card">
    <div class="row"><h2>{title}</h2><span class="badge push">修訂 {pin.revision}</span></div>
    <dl>
      <div><dt>工作 ID</dt><dd><code>{pin.jobId}</code></dd></div>
      <div><dt>版本 ID</dt><dd><code>{pin.versionId}</code></dd></div>
      <div><dt>註冊 ID</dt><dd><code>{pin.registrationId}</code></dd></div>
      <div><dt>版本摘要</dt><dd><code>{pin.digest}</code></dd></div>
    </dl>
  </section>;
}

function Evidence({ review }: { review: WorkflowReleaseReview }) {
  const m = review.manifest;
  const l = m.limits;
  const labels = { connection: "連線 ID", environment: "環境", visibility: "可見性" };
  return <div class="stack">
    <section class="card release-diff">
      <div class="row"><Layers3/><h2>{m.alias}</h2><span class="badge push">私有版本 v{m.privateRevision}</span></div>
      <p>{m.tenant} / {m.project} · {m.delegated ? "含專家委派" : "無專家委派"} · 必要節點 {m.nodes.join("、")}</p>
      <table aria-label="工作流程發布差異">
        <thead><tr><th>項目</th><th>私有測試</th><th>模擬目標</th></tr></thead>
        <tbody>{m.changes.map(c => <tr key={c.field} class="changed">
          <th scope="row">{labels[c.field]}</th>
          <td data-side="私有測試"><code>{c.from}</code></td>
          <td data-side="模擬目標"><code>{c.to}</code></td>
        </tr>)}</tbody>
      </table>
      <dl>
        <div><dt>版本 ID</dt><dd><code>{m.versionId}</code></dd></div>
        <div><dt>版本摘要</dt><dd><code>{m.definitionDigest}</code></dd></div>
        <div><dt>審核摘要</dt><dd><code>{review.reviewDigest}</code></dd></div>
        <div><dt>執行上限</dt><dd>{l.maxAttempts} 次嘗試 · {l.maxSeconds} 秒 · {l.maxTokens} tokens
          {l.maxCostUnits !== undefined && " · " + l.maxCostUnits + " 成本單位"}</dd></div>
      </dl>
      <details><summary>核對測試與綁定證據</summary>
        <dl>{[["測試事件", m.testEvent], ["私有綁定摘要", m.privateBinding], ["讀取設定摘要", m.profile],
          ["代理卡摘要", m.cardDigest]].map(([name, value]) =>
          <div key={name}><dt>{name}</dt><dd><code>{value}</code></dd></div>)}</dl>
      </details>
    </section>
    {m.baseline ? <Pin title="目前生效版本" pin={m.baseline}/> : <p>目前尚無生效版本。</p>}
    {m.rollbackOf && <Pin title="回滾來源" pin={m.rollbackOf}/>}
  </div>;
}

function Decision({ review, reset }: { review: WorkflowReleaseReview; reset: (error: string) => void }) {
  const [confirmed, setConfirmed] = useState(false);
  const [busy, setBusy] = useState(false);
  const [job, setJob] = useState("");
  const [retry, setRetry] = useState("");
  const [expired, setExpired] = useState(review.expiresAt * 1000 <= Date.now());
  const restoring = !!review.manifest.rollbackOf;
  useEffect(() => {
    const timer = setTimeout(() => setExpired(true), review.expiresAt * 1000 - Date.now());
    return () => clearTimeout(timer);
  }, [review]);

  async function approve() {
    if (job || busy || !confirmed || (expired && !retry)) return;
    const key = retry || crypto.randomUUID();
    setBusy(true);
    try { setJob(await approveWorkflowRelease(review, key)); }
    catch (e) {
      const code = e instanceof Failure ? e.status : 0;
      if ([400, 401, 403, 404, 409, 422].includes(code)) reset(problem(code));
      else setRetry(key);
    } finally { setBusy(false); }
  }

  if (job) return <section class="card" role="status">
    <div class="row"><Clock3/><h2>{restoring ? "工作流程回滾已排隊" : "工作流程發布已排隊"}</h2></div>
    <p>請保存工作 ID。發布服務仍須核對兩個節點並通過基本功能測試，才會切換流量。</p>
    <dl><div><dt>工作 ID</dt><dd><code>{job}</code></dd></div></dl>
  </section>;
  return <section class="card release-approval">
    <div class="row"><ShieldCheck/><h2>{restoring ? "核准模擬回滾" : "核准模擬發布"}</h2></div>
    <p>{restoring ? "以先前版本建立新修訂。既有任務沿用原版本。" : "只會在模擬目標建立工作。"}</p>
    <p>核准期限至 {new Date(review.expiresAt * 1000).toLocaleString("zh-TW", { hour12: false })}。</p>
    <label><input type="checkbox" checked={confirmed} disabled={expired || busy || !!retry}
      onChange={e => setConfirmed(e.currentTarget.checked)}/>
      {restoring ? "我已核對回滾來源、目前版本與審核摘要" : "我已核對測試證據、目標與審核摘要"}</label>
    {retry ? <p role="alert">未確認收據。請留在此頁，以原請求重試。</p> :
      expired && <p role="alert">期限已過，請重新審核。</p>}
    <div class="row release-links">
      <button class="primary" disabled={busy || !confirmed || (expired && !retry)} onClick={approve}>
        {busy ? "送出中…" : retry ? "以原請求重試" : restoring ? "核准工作流程回滾並排隊" : "核准工作流程發布並排隊"}
      </button>
      {!retry && <button disabled={busy} onClick={() => reset("")}>重新審核</button>}
    </div>
  </section>;
}

export function WorkflowRelease() {
  const [version, setVersion] = useState("");
  const [rollback, setRollback] = useState(false);
  const [source, setSource] = useState("");
  const [review, setReview] = useState<WorkflowReleaseReview>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const valid = uuid.test(version) && (!rollback || uuid.test(source));

  async function inspect() {
    if (busy || !valid) return;
    setBusy(true);
    setError("");
    try { setReview(await reviewWorkflowRelease(version, rollback ? source : undefined)); }
    catch (e) { setError(problem(e instanceof Failure ? e.status : 0)); }
    finally { setBusy(false); }
  }

  return <div class="releases workflow-release">
    <header><div><h1>工作流程發布</h1><p>將已通過私有測試的工作流程送往模擬目標。</p></div>
      <a class="button" href="#releases"><ArrowLeft/>返回發布審批</a></header>
    {review ? <div class="columns">
      <Evidence review={review}/>
      <Decision review={review} reset={message => { setReview(undefined); setError(message); }}/>
    </div> : <form class="card stack" onSubmit={e => { e.preventDefault(); void inspect(); }}>
      <label>操作
        <select disabled={busy} value={rollback ? "rollback" : "release"} onChange={e => {
          setRollback(e.currentTarget.value === "rollback"); setSource(""); setError("");
        }}><option value="release">發布新版本</option><option value="rollback">回滾至先前版本</option></select>
      </label>
      <label>工作流程版本 ID
        <input disabled={busy} placeholder="私有測試版本的識別碼" value={version}
          onInput={e => { setVersion(e.currentTarget.value.trim()); setError(""); }}/>
      </label>
      {rollback && <label>回滾來源工作 ID
        <input disabled={busy} placeholder="先前已停止接收新任務的發布工作" value={source}
          onInput={e => { setSource(e.currentTarget.value.trim()); setError(""); }}/>
      </label>}
      {error && <p class="release-warning" role="alert">{error}</p>}
      <button class="primary" disabled={busy || !valid}>{busy ? "讀取中…" : "核對發布條件"}</button>
    </form>}
  </div>;
}
