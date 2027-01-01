import { useEffect, useState } from "preact/hooks";
import { ArrowLeft, Clock3, Layers3, ShieldCheck } from "lucide-preact";
import { approvePrivateCandidate, Failure, queuePrivateCandidate, reviewPrivateCandidate,
  uuid, type PrivateReview } from "../api/studio";

function problem(status: number) {
  if (status === 401 || status === 403) return "請確認發布者角色、沙盒連線權限與核准期限。";
  if (status === 404) return "找不到凍結版本，或此環境尚未啟用私有審核。";
  if (status === 409) return "審核資料已變更或核准已使用。請重新核對版本。";
  if (status === 422) return "版本不符合沙盒註冊條件，請檢查設定與 Skill 權限。";
  return "無法讀取審核資料，請稍後重試。";
}

function Details({ review: r }: { review: PrivateReview }) {
  const base = r.baseline;
  return <section class="card release-diff">
    <div class="row"><Layers3/><h2>{r.agentName}</h2><span class="badge push">私有 · {r.environment}</span></div>
    <p>{r.tenant} / {r.project} · {r.target} · {r.alias}</p>
    <dl>{[
      ["版本 ID", r.versionId], ["註冊名稱", r.registrationName], ["必要節點", r.requiredNodes.join("、")],
      ["版本摘要", r.definitionDigest], ["連線綁定摘要", r.bindingDigest], ["審核摘要", r.reviewDigest],
      [base ? "變更欄位" : "初始欄位", r.changedFields.join("、") || "無變更"],
      ...(base ? [["目前版本 ID", base.versionId], ["目前部署 ID", base.deploymentId],
        ["目前版本摘要", base.definitionDigest], ["目前審核摘要", base.reviewDigest]] : [["目前部署", "尚無生效版本"]]),
    ].map(([name, value]) => <div key={name}><dt>{name}</dt><dd><code>{value}</code></dd></div>)}</dl>
  </section>;
}

function Approval({ review, reset }: { review: PrivateReview; reset: (message: string) => void }) {
  const [confirmed, setConfirmed] = useState(false);
  const [approval, setApproval] = useState("");
  const [job, setJob] = useState("");
  const [busy, setBusy] = useState(false);
  const [retry, setRetry] = useState("");
  const [expired, setExpired] = useState(review.expiresAt * 1000 <= Date.now());
  useEffect(() => {
    const timer = setTimeout(() => setExpired(true), review.expiresAt * 1000 - Date.now());
    return () => clearTimeout(timer);
  }, [review]);

  async function submit() {
    if (!confirmed || busy || job || (expired && !retry)) return;
    const operation = retry || crypto.randomUUID();
    setBusy(true);
    try {
      if (approval) setJob(await queuePrivateCandidate(review.versionId, approval, operation));
      else setApproval(await approvePrivateCandidate(review, operation));
      setRetry("");
    } catch (e) {
      const code = e instanceof Failure ? e.status : 0;
      if ([400, 401, 403, 404, 409, 422].includes(code)) reset(problem(code));
      else setRetry(operation);
    } finally { setBusy(false); }
  }

  return <section class="card release-approval">
    <div class="row" role="status">{job ? <Clock3/> : <ShieldCheck/>}
      <h2>{job ? "私有註冊已排隊" : approval ? "已核准，等待排隊" : "核准私有註冊"}</h2>
    </div>
    <p>核准期限至 {new Date(review.expiresAt * 1000).toLocaleString("zh-TW", { hour12: false })}。</p>
    {approval && <dl>
      <div><dt>核准 ID</dt><dd><code>{approval}</code></dd></div>
      {job && <div><dt>工作 ID</dt><dd><code>{job}</code></dd></div>}
    </dl>}
    {job ? <p>收據僅確認排隊。發布服務仍須完成註冊與節點驗證，才能啟用私有預覽。</p> : <>
      {!approval && <label><input type="checkbox" checked={confirmed} disabled={busy || expired || !!retry}
        onChange={e => setConfirmed(e.currentTarget.checked)}/>我已核對私有目標、版本與審核摘要</label>}
      {retry ? <p role="alert">未確認收據。請留在此頁，以原請求重試。</p> :
        expired && <p role="alert">核准期限已過，請重新核對版本。</p>}
      <div class="row release-links">
        <button class="primary" disabled={busy || !confirmed || (expired && !retry)} onClick={submit}>
          {busy ? "送出中…" : retry ? "以原請求重試" : approval ? "排入私有註冊佇列" : "核准此版本"}
        </button>
        {!retry && <button disabled={busy} onClick={() => reset("")}>重新核對版本</button>}
      </div>
    </>}
  </section>;
}

export function PrivateCandidate({ initial }: { initial?: string }) {
  const [version, setVersion] = useState(initial && uuid.test(initial) ? initial : "");
  const [review, setReview] = useState<PrivateReview>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  async function inspect() {
    if (busy || !uuid.test(version)) return;
    setError("");
    setBusy(true);
    try { setReview(await reviewPrivateCandidate(version)); }
    catch (e) { setError(problem(e instanceof Failure ? e.status : 0)); }
    finally { setBusy(false); }
  }
  return <div class="releases">
    <header><div><h1>審核私有版本</h1><p>發布者可核對凍結版本，核准後另行排入沙盒佇列。</p></div>
      <a class="button" href="#releases"><ArrowLeft/>返回發布審批</a></header>
    <div class="stack">
      {error && <div role="alert" class="card release-warning">{error}</div>}
      {review ? <div class="columns">
        <Details review={review}/>
        <Approval review={review} reset={message => { setReview(undefined); setError(message); }}/>
      </div> : <form class="card private-lookup" onSubmit={e => { e.preventDefault(); void inspect(); }}>
        <label>凍結版本 ID<span class="hint">可從 Builder 帶入，或從 Playground 複製。</span>
          <input value={version} placeholder="輸入凍結版本的 UUID"
            disabled={busy} onInput={e => { setVersion(e.currentTarget.value.trim()); setError(""); }}/>
        </label>
        <button class="primary" disabled={busy || !uuid.test(version)}>{busy ? "讀取中…" : "核對版本"}</button>
      </form>}
    </div>
  </div>;
}
