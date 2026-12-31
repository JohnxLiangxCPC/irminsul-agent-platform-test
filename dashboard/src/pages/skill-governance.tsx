import { useEffect, useState } from "preact/hooks";
import { ArrowLeft, Bell, CircleOff, Network, Search } from "lucide-preact";
import { Failure, revokeSkill, skillAudit, skillImpact, skillNotices,
  type SkillEvidence, type SkillImpact, type SkillNotice, type SkillRelease } from "../api/studio";

const date = (micros: number) => new Date(micros / 1000).toLocaleString("zh-TW");

export function Notices() {
  const [rows, setRows] = useState<SkillNotice[]>([]);
  const [more, setMore] = useState(false);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  async function load() {
    setBusy(true);
    try {
      const page = await skillNotices(rows.at(-1));
      setRows(rows.concat(page));
      setMore(page.length === 50);
      setFailed(false);
    } catch {
      setRows([]);
      setFailed(true);
    } finally {
      setBusy(false);
    }
  }
  useEffect(() => { void load(); }, []);
  if (!rows.length && !failed) return null;
  return <section class="card" aria-label="我的撤銷通知">
    <div class="row"><Bell/><h2>我的撤銷通知</h2></div>
    <div class="skill-log">{rows.map(row => <div class="review-entry" key={row.ordinal}>
      <strong>{row.name} · {row.version} 已撤銷</strong>
      <p>{row.kind} · {row.consumerName}</p><code>{row.consumerVersionId}</code>
      <small>{date(row.revokedAtMicros)}</small>
    </div>)}</div>
    {failed && <p role="alert">無法取得撤銷通知。</p>}
    {(failed || more) && <button disabled={busy} onClick={load}>{failed ? "重試" : "更早的通知"}</button>}
  </section>;
}

type Target = { name: string, version: string, id: string };
export function Impact({ target, page, more, invalidate, lock }: {
  target: Target, page: SkillImpact, more: (page: SkillImpact) => void,
  invalidate?: () => void, lock?: (busy: boolean) => void,
}) {
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const [hasMore, setHasMore] = useState(page.bindings.length === 50);
  async function older() {
    lock?.(true);
    setBusy(true);
    try {
      const next = await skillImpact(target.name, target.version, page.bindings.at(-1)?.ordinal);
      if (next.releaseId !== target.id || next.revocationId !== page.revocationId) throw new Failure(409);
      more({ ...next, bindings: page.bindings.concat(next.bindings) });
      setHasMore(next.bindings.length === 50);
    } catch {
      setFailed(true);
      invalidate?.();
    } finally {
      lock?.(false);
      setBusy(false);
    }
  }
  return <div class="impact-list">
    <div class="row"><Network/><h2>影響範圍</h2>
      {page.revocationId && <span class="badge blocked">已撤銷</span>}</div>
    {failed ? <p role="alert">無法確認最新狀態，請重新查詢。</p> : <>
      {!page.bindings.length && <p>尚無 Agent 或 Workflow 綁定此版本。</p>}
      {page.bindings.map(row => <div key={row.ordinal} class="review-entry">
        <strong>{row.kind === "agent" ? "Agent" : "Workflow"} · {row.consumerName}</strong>
        <small>負責人　{row.ownerId}</small>
        <small>版本　<code>{row.consumerVersionId}</code></small>
        {row.deploymentIds.map(id => <small key={id}>部署　<code>{id}</code></small>)}
      </div>)}
      {hasMore && <button disabled={busy} onClick={older}>更多綁定</button>}
    </>}
  </div>;
}

export function Revoke({ row, done, lock }: { row: SkillRelease, done: (id: string) => void, lock: (busy: boolean) => void }) {
  const [confirm, setConfirm] = useState(false);
  const [reason, setReason] = useState("");
  const [key, setKey] = useState("");
  const [error, setError] = useState("");
  const [retry, setRetry] = useState(false);
  async function submit() {
    lock(true);
    setError("");
    try {
      const result = await revokeSkill(row, reason.trim(), key);
      done(result.eventId);
    } catch (err) {
      const status = err instanceof Failure ? err.status : 0;
      if (status === 422) setError("請填寫原因，並移除網址或機密資訊。");
      else if (status >= 400 && status < 500) done("");
      else {
        setRetry(true);
        setError("無法確認撤銷結果。請用相同請求重試，或重新查詢版本。");
      }
    } finally {
      lock(false);
    }
  }
  if (!confirm) return <button class="revoke-start" onClick={() => {
    setReason(""); setError(""); setKey(crypto.randomUUID()); setConfirm(true); setRetry(false);
  }}><CircleOff/>撤銷版本</button>;
  return <div class="skill-confirm skill-divider">
    <h2>永久撤銷 {row.name} · {row.version}</h2>
    <p>撤銷後無法重新啟用或重用版本號。已綁定的負責人會收到通知。</p>
    <code>{row.digest}</code>
    <label>撤銷原因<textarea maxLength={1024} disabled={retry} value={reason}
      placeholder="請說明撤銷原因，避免輸入機密資訊。" onInput={e => setReason(e.currentTarget.value)}/></label>
    {error && <p class="warning" role="alert">{error}</p>}
    <div class="row skill-buttons">
      <button onClick={() => retry ? done("") : setConfirm(false)}>{retry ? "關閉確認畫面" : "取消"}</button>
      <button class="revoke-confirm" disabled={!reason.trim()} onClick={submit}>{retry ? "重試撤銷" : "確認永久撤銷"}</button>
    </div>
  </div>;
}

function AuditImpact({ target }: { target: Target }) {
  const [page, setPage] = useState<SkillImpact>();
  const [failed, setFailed] = useState(false);
  async function inspect() {
    try {
      const result = await skillImpact(target.name, target.version);
      if (result.releaseId !== target.id) throw new Failure(409);
      setPage(result);
    } catch { setFailed(true); }
  }
  if (failed) return <p role="alert">無法確認這筆版本紀錄。</p>;
  return page ? <Impact target={target} page={page} more={setPage}/> :
    <button onClick={inspect}>查看影響範圍</button>;
}

export function Audit({ initial, back }: { initial: string, back: () => void }) {
  const [filters, setFilters] = useState({ name: initial, version: "", actor: "", eventType: "" });
  const [rows, setRows] = useState<SkillEvidence[]>();
  const [more, setMore] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  async function search(append = false) {
    setBusy(true);
    setError("");
    if (!append) setRows(undefined);
    try {
      const query = Object.fromEntries(Object.entries(filters).filter(([, value]) => value.trim())
        .map(([key, value]) => [key, value.trim()]));
      const page = await skillAudit({ ...query, before: append ? rows?.at(-1)?.sourceSequence : undefined });
      setRows(append && rows ? rows.concat(page) : page);
      setMore(page.length === 50);
    } catch (err) {
      setRows(undefined);
      setError(err instanceof Failure && err.status === 403 ? "需要這個專案的稽核權限。" : "無法取得稽核紀錄，請重新查詢。");
    } finally { setBusy(false); }
  }
  const labels = { name: "Skill 名稱", version: "版本", actor: "操作者", eventType: "事件類型" };
  return <div class="skills">
    <header><div><h1>稽核搜尋</h1><p>依專案查詢 Skill 事件與決策紀錄。</p></div>
      <button onClick={back}><ArrowLeft/>返回登錄庫</button></header>
    <fieldset class="skill-workspace" disabled={busy}>
      <form class="card" onSubmit={e => { e.preventDefault(); void search(); }}>
        <h2>篩選條件</h2>
        {Object.entries(labels).map(([key, label]) => <label key={key}>{label}
          <input value={filters[key as keyof typeof filters]} placeholder={key === "eventType" ? "skill_release_revoked" : "全部"}
            maxLength={256} onInput={e => { setFilters({ ...filters, [key]: e.currentTarget.value }); setRows(undefined); }}/>
        </label>)}
        <button class="primary skill-save"><Search/>搜尋事件</button>
      </form>
      <div class="stack">
        {error ? <div class="warning" role="alert">{error}</div> :
          !rows?.length && <section class="card skill-guide"><h2>{rows ? "沒有符合條件的事件" : "查詢稽核紀錄"}</h2>
            <p>欄位採完整比對。清空條件可查詢包含存取遭拒在內的所有 Skill 事件。</p></section>}
        {rows?.map(row => <article key={row.eventId} class="card skill-evidence">
          <div class="row skill-review-status"><strong>{row.eventType}</strong><span>{date(row.recordedAtMicros)}</span></div>
          <h2>{row.skillName ? row.skillName + " · " + row.skillVersion + " · #" + row.skillRevision : row.projectId}</h2>
          <p>{row.actorId} · {row.outcome} · {row.reasonCode}</p>
          {row.skillSource && <small>來源　{row.skillSource} · {row.skillValidation ?? row.reasonCode}</small>}
          {row.skillDigest && <small>摘要　<code>{row.skillDigest}</code></small>}
          <small>事件　<code>{row.eventId}</code></small>
          {row.taskId && <small>任務　<code>{row.taskId}</code></small>}
          {row.runId && <small>執行紀錄　<code>{row.runId}</code></small>}
          {row.eventType === "skill_rollback" && row.operationId && <small>回滾作業　<code>{row.operationId}</code></small>}
          {row.workflowVersionId && <small>流程版本　<code>{row.workflowVersionId}</code></small>}
          {row.visitId && <small>節點執行　<code>{row.visitId}</code></small>}
          {row.versionId && <small>Agent 版本　<code>{row.versionId}</code></small>}
          {row.releaseId && row.skillName && row.skillVersion && <>
            <small>版本　<code>{row.releaseId}</code></small>
            <AuditImpact target={{ name: row.skillName, version: row.skillVersion, id: row.releaseId }}/>
          </>}
        </article>)}
        {rows && more && <button onClick={() => search(true)}>更早的事件</button>}
      </div>
    </fieldset>
  </div>;
}
