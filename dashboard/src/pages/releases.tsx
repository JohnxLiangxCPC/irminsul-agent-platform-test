import { useEffect, useState } from "preact/hooks";
import { ArrowRight, Check, CircleAlert, Clock3, FlaskConical, Layers3, RefreshCw, ShieldCheck } from "lucide-preact";
import { approveRelease, candidates, Failure, readRelease, reviewRelease,
  type ComparisonValue, type Release, type ReleaseCandidate, type ReleaseReview } from "../api/studio";
import "./releases.css";
import { Evaluation } from "./evaluation";

const fields: Record<string, string> = {
  environment: "環境", deployment: "部署識別", alias: "代理別名", definition: "版本摘要",
  binding: "連線綁定摘要", endpoint: "端點摘要", runtimeImage: "執行映像摘要",
  schema: "工具結構摘要", toolTarget: "工具目標摘要", permission: "工具權限",
  toolCalling: "模型工具呼叫", modelOutput: "模型輸出上限", maxOutput: "專案輸出上限",
  limits: "執行限制", memory: "記憶模式",
};
const values: Record<string, string> = {
  read: "唯讀", write: "可寫入", task: "單次任務", session: "工作階段", disabled: "不支援", unknown: "未確認",
};
const states = {
  queued: "等待註冊", running: "處理中", pending: "等待節點回報", blocked: "已阻擋",
  unknown: "等待核對結果", completed: "節點已確認",
};
const phases = { register: "註冊", validate: "驗證代理卡", publish: "發布修訂", status: "節點回報", smoke: "基本功能測試" };
function status(job: Release) {
  if (job.deployment === "active") return "已生效";
  if (job.deployment === "draining") return "已停止接收新任務";
  if (job.state === "pending" && job.phase !== "status") return "等待" + phases[job.phase];
  return states[job.state];
}
const label = { same: "相符", changed: "變更", retest: "需重測" };
const time = (seconds: number) => new Date(seconds * 1000).toLocaleString("zh-TW", { hour12: false });

function format(value: ComparisonValue) {
  if (value === null) return "未授權或未確認";
  if (typeof value === "boolean") return value ? "支援" : "不支援";
  if (typeof value === "number") return value.toLocaleString("zh-TW");
  if (typeof value === "object") return <>
    模型 {value.maxModelCalls} 次 · 工具 {value.maxToolCalls} 次<br/>
    {value.maxWallSeconds} 秒 · {value.maxToolResultBytes} bytes
  </>;
  return values[value] ?? <code>{value}</code>;
}

function problem(error: unknown) {
  const code = error instanceof Failure ? error.status : 0;
  if (code === 401 || code === 403) return "需要發布者角色，並取得沙盒與目標環境的連線權限。";
  if (code === 404) return "找不到這筆發布紀錄，或此環境尚未啟用模擬發布。";
  if (code === 409) return "審批資料已變更或證據不完整。請重新整理後再核對。";
  return "無法確認發布狀態。請重新整理，先核對既有工作。";
}

function Comparison({ review }: { review: ReleaseReview }) {
  const m = review.manifest;
  const checks = m.checks.filter(c => !m.evaluation || !c.field.startsWith("evaluation."));
  const changed = checks.filter(c => c.status !== "same").length;
  return <section class="card release-diff">
    <div class="row"><Layers3/><h2>部署差異</h2><span class="badge push">{changed} 項差異</span></div>
    <p>{m.tenant} / {m.project} · {m.baseline ? "目前生效版本 " + m.baseline.definitionDigest : "目標尚無生效版本"}</p>
    <table aria-label="沙盒與目標環境比較">
      <thead><tr><th>檢查項目</th><th>沙盒</th><th>模擬目標</th><th>結果</th></tr></thead>
      <tbody>{checks.map(check => <tr key={check.field} class={check.status}>
        <th scope="row">{fields[check.field] ?? check.field}</th>
        <td data-side="沙盒">{format(check.sandbox)}</td><td data-side="模擬目標">{format(check.target)}</td>
        <td><span>{label[check.status]}</span></td>
      </tr>)}</tbody>
    </table>
    <details>
      <summary>核對完整識別與摘要</summary>
      <dl>{[
        ["版本 ID", m.versionId], ["私有預覽 ID", m.sourcePreview], ["私有審批摘要", m.sourceReview],
        ["測試事件", m.testEvent ?? "尚無完成紀錄"], ["審批摘要", review.reviewDigest],
        ...(m.baseline ? [["目前部署 ID", m.baseline.deploymentId], ["目前版本 ID", m.baseline.versionId],
          ["目前審批摘要", m.baseline.reviewDigest]] : []),
      ].map(([name, value]) => <div key={name}><dt>{name}</dt><dd><code>{value}</code></dd></div>)}</dl>
    </details>
  </section>;
}

function Review({ candidate }: { candidate: ReleaseCandidate }) {
  const [review, setReview] = useState<ReleaseReview>();
  const [job, setJob] = useState<Release>();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [confirmed, setConfirmed] = useState(false);
  const [expired, setExpired] = useState(false);
  useEffect(() => {
    if (candidate.releaseId) {
      void readRelease(candidate, candidate.releaseId).then(setJob).catch(e => setError(problem(e)));
    } else if (candidate.state === "completed") {
      void reviewRelease(candidate).then(setReview).catch(e => setError(problem(e)));
    }
  }, [candidate]);
  useEffect(() => {
    if (!review) return;
    const timer = setTimeout(() => setExpired(true), Math.max(0, review.expiresAt * 1000 - Date.now()));
    return () => clearTimeout(timer);
  }, [review]);

  const rollback = async () => {
    if (busy || job?.deployment !== "draining") return;
    setBusy(true);
    try {
      setReview(await reviewRelease(candidate));
      setConfirmed(false);
      setJob(undefined);
    } catch (e) { setError(problem(e)); }
    finally { setBusy(false); }
  };
  const restoring = review?.manifest.action === "rollback_fixture";
  const approve = async () => {
    if (busy || !confirmed || !review?.manifest.eligible || expired || job || error) return;
    setBusy(true);
    try {
      setJob(await approveRelease(review, crypto.randomUUID()));
    } catch (e) {
      setError(problem(e));
      setReview(undefined);
    } finally { setBusy(false); }
  };

  const evaluation = review?.manifest.evaluation;
  const blocked = evaluation?.cases.some(c => c.audit !== "complete" || c.reason !== "passed");
  const reason = !candidate.tested ? "請先在 Playground 完成這個版本的測試。" :
    blocked ? "評測或稽核未通過" :
    review && !review.manifest.eligible ? "目標能力或設定與測試結果不符。請重新驗證並測試後再核准。" :
    expired ? "審批已逾時。請重新整理並核對最新差異。" : "";
  const pending = !review && !job && candidate.state === "completed";
  return <div class="stack">
    {error && <div role="alert" class="card release-warning"><CircleAlert/>{error}</div>}
    <div class="release-stages">
      <section class="card">
        <div class="row"><FlaskConical/><h2>私有預覽</h2>
          <span class={"badge push " + (candidate.tested ? "compatible" : "draft")}>
            {candidate.state !== "completed" ? states[candidate.state] : candidate.tested ? "測試通過" : "等待測試"}
          </span>
        </div>
        <p>核准人 {candidate.approvedBy} · 沙盒</p>
        <p>已確認節點　{candidate.nodes.join("、") || "尚無回報"}</p>
      </section>
      <ArrowRight/>
      <section class={"card " + (job?.deployment === "active" && !error ? "release-active" : "")}>
        <div class="row"><ShieldCheck/><h2>公開註冊 · 模擬</h2>
          <span class={"badge push " + (job?.deployment === "active" && !error ? "compatible" : "draft")}>
            {error ? "無法確認" : job ? status(job) :
            pending ? "核對中" : reason || !review ? "暫停審批" : "待核准"}</span>
        </div>
        {job ? <>
          <p>核准人 {job.approvedBy} · 核准期限 {time(job.expiresAt)}</p>
          <p>已確認節點　{job.nodes.join("、") || "尚無回報"}</p>
          {job.phase === "status" && job.state === "pending" &&
            <p>等待回報　{["node-a", "node-b"].filter(node => !job.nodes.includes(node)).join("、")}</p>}
          {!!job.rejectedNodes.length && <p class="release-warning">拒絕修訂　{job.rejectedNodes.join("、")}</p>}
        </> : <>
          <p>目標環境　target-fixture</p><p>部署識別　review-public</p>
        </>}
      </section>
    </div>
    {job && <section class="card release-receipt" role="status">
      <div class="row">
        {job.state === "completed" ? <Check/> : job.state === "blocked" ? <CircleAlert/> : <Clock3/>}
        <h2>{job.action === "rollback_fixture" ? "回滾" : "發布"}工作{job.state === "completed" ? "已完成" :
          job.state === "blocked" ? "已停止" : job.state === "queued" ? "已建立" : "進度"}</h2>
      </div>
      <p>{job.target} · {job.alias} · {job.environment}</p>
      <p>{job.deployment === "active" ? "兩個節點都已確認，模擬基本功能測試通過。" :
          job.deployment === "draining" ? "既有任務沿用原版本。回滾需重新核准並發布新修訂。" :
          job.state === "blocked" ? phases[job.phase] + "未通過，這筆工作已停止。" :
          job.state === "unknown" ? "回應未確認。發布服務會先查詢原工作，請勿重複提交。" :
          "需要兩個節點確認並通過基本功能測試後才會生效。核准不會切換流量。"}</p>
      <dl>{[["階段", phases[job.phase]], ["註冊 ID", job.registrationId ?? "尚未確認"],
        ["修訂", job.revision?.toString() ?? "尚未確認"], ["測試任務", job.smokeTask ?? "尚未通過"],
        ["工作 ID", job.releaseId], ["核准 ID", job.approvalId], ["審批摘要", job.reviewDigest],
        ["版本摘要", job.definitionDigest]].map(([name, value]) =>
        <div key={name}><dt>{name}</dt><dd><code>{value}</code></dd></div>)}</dl>
      {job.deployment === "draining" && !error &&
        <button disabled={busy} onClick={rollback}>核對回滾差異</button>}
    </section>}
    {!error && !job && reason && !blocked && <div class="card release-warning" role="status"><CircleAlert/>{reason}</div>}
    {!error && !job && pending && <p role="status">正在核對發布證據…</p>}
    {review && !job && <>
      {evaluation && <Evaluation report={evaluation}/>}
      <Comparison review={review}/>
      <section class="card release-approval">
        <h2>{restoring ? "核准模擬回滾" : "核准模擬發布"}</h2>
        {restoring && <p>將重新發布先前核准的版本。原工作 ID　<code>{review.manifest.rollbackOf}</code></p>}
        <p>核准期限至 {time(review.expiresAt)}。只建立模擬發布工作，不會連線至正式環境。</p>
        <p>需要確認的節點　{review.manifest.requiredNodes.join("、")}</p>
        <label><input type="checkbox" checked={confirmed} disabled={!!reason || busy}
          onChange={e => setConfirmed(e.currentTarget.checked)}/>我已核對目標環境與版本摘要</label>
        <button class="primary" disabled={busy || !confirmed || !!reason} onClick={approve}>
          <Check/>{busy ? "送出中…" : restoring ? "核准回滾並排入佇列" : "核准並排入佇列"}
        </button>
      </section>
    </>}
  </div>;
}

export function Releases() {
  const [list, setList] = useState<ReleaseCandidate[]>();
  const [error, setError] = useState("");
  const [id, setId] = useState("");
  const refresh = async () => {
    setError("");
    setList(undefined);
    try {
      const items = await candidates();
      setList(items);
      setId(current => items.some(row => row.previewId === current) ? current : items[0]?.previewId ?? "");
    } catch (e) { setError(problem(e)); }
  };
  useEffect(() => { void refresh(); }, []);
  const selected = list?.find(row => row.previewId === id);
  return <div class="releases">
    <header><div><h1>發布審批</h1><p>比較已測試的私有版本與模擬發布目標。</p></div>
      <div class="row release-links">
        <a class="button" href="#releases/workflow"><Layers3/>工作流程發布</a>
        <a class="button" href="#releases/private"><ShieldCheck/>審核私有版本</a>
        <button onClick={refresh} disabled={!list && !error}><RefreshCw/>重新整理</button>
      </div></header>
    {error ? <section class="card notice" role="alert"><CircleAlert/><h2>無法讀取發布紀錄</h2><p>{error}</p></section> :
      !list ? <p role="status">正在讀取候選版本…</p> :
      !selected ? <section class="card notice"><Layers3/><h2>尚無候選版本</h2><p>請先完成私有預覽部署。</p></section> :
      <>
        <label class="release-select">候選版本
          <select value={id} onChange={e => setId(e.currentTarget.value)}>
            {list.map(row => <option key={row.previewId} value={row.previewId}>
              PR Summarizer · v{row.version} · {row.definitionDigest.slice(7, 19)}
            </option>)}
          </select>
        </label>
        <Review candidate={selected} key={selected.previewId}/>
      </>}
  </div>;
}
