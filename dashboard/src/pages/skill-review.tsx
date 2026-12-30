import { useEffect, useState } from "preact/hooks";
import { ArrowLeft, ArrowRight, CheckCircle2, Inbox, RefreshCw } from "lucide-preact";
import { Failure, decideSkill, skillReview, submissions,
  type SkillComparison, type SkillDecision, type SkillReview, type SkillSubmission } from "../api/studio";

export function Changes({ view }: { view: SkillComparison }) {
  const { base, target, changes } = view;
  const { files, toolsAdded, toolsRemoved, previousSummary, changeSummary } = changes;
  return <section class="card skill-changes" aria-label="修訂內容">
    <div class="row"><h2>{target.name} · {target.version}</h2>
      <span class="badge compatible push"><CheckCircle2/>套件驗證通過</span>
    </div>
    <p>{target.author} · {new Date(target.recordedAtMicros / 1000).toLocaleString("zh-TW")}</p>
    <dl>
      <div><dt>修訂</dt><dd>#{target.revision}</dd></div>
      <div><dt>來源</dt><dd><code>{target.source}</code></dd></div>
      <div><dt>內容摘要</dt><dd><code>{target.digest}</code></dd></div>
    </dl>
    <h3>變更說明</h3>
    {base && previousSummary !== changeSummary && <del>{previousSummary}</del>}
    <p>{changeSummary}</p>
    <div class="skill-divider row">
      <h3>{base ? "修訂差異" : "全部內容"}</h3>
      {base && <span class="row push">#{base.revision} <ArrowRight/> #{target.revision}</span>}
    </div>
    {base && base.version !== target.version && <p>版本由 {base.version} 變更為 {target.version}</p>}
    <h4>工具權限</h4>
    {toolsAdded.length + toolsRemoved.length === 0 && <p>{base ? "權限未變更" : "未宣告工具"}</p>}
    {toolsRemoved.map(t => <del key={t.namespace + "/" + t.name}>移除 {t.namespace} / {t.name} · 唯讀</del>)}
    {toolsAdded.map(t => <ins key={t.namespace + "/" + t.name}>新增 {t.namespace} / {t.name} · 唯讀</ins>)}
    <h4>檔案 · {files.length}</h4>
    {!files.length && <p>檔案未變更</p>}
    {files.map(f => <details key={f.path} open>
      <summary>{f.after === null ? "刪除" : f.before === null ? "新增" : "修改"}　{f.path}</summary>
      {f.before !== null && <del>{f.before}</del>}
      {f.after !== null && <ins>{f.after}</ins>}
    </details>)}
  </section>;
}

const labels = {
  approve: "已核准並登錄", pending: "待審核", request_changes: "要求修改", reject: "已拒絕", superseded: "已有新修訂",
};
const date = (micros: number) => new Date(micros / 1000).toLocaleString("zh-TW");

// Remember the server cursor independently of how many rows are still pending.
export function useSubmissions() {
  const [rows, setRows] = useState<SkillSubmission[]>([]);
  const [cursor, setCursor] = useState<number>();
  function replace(page: SkillSubmission[] = []) {
    setRows(page);
    setCursor(page.length === 50 ? page.at(-1)?.ordinal : undefined);
  }
  async function older(name?: string) {
    if (!cursor) return;
    const page = await submissions(name, cursor);
    setRows(rows.concat(page));
    setCursor(page.length === 50 ? page.at(-1)?.ordinal : undefined);
  }
  function remove(id: string) {
    setRows(rows.filter(row => row.id !== id));
  }
  return { rows, cursor, replace, older, remove };
}

export function ReviewHistory({ list, more, select }: {
  list: ReturnType<typeof useSubmissions>, more: () => void, select?: (row: SkillSubmission) => void,
}) {
  return <section class="card" aria-label="審核紀錄">
    <h2>審核紀錄</h2>
    <div class="skill-log">{list.rows.map(row => <article class="review-entry" key={row.id}>
      <div class="row">
        {select ? <button onClick={() => select(row)}>檢視 #{row.revision}</button> : <strong>#{row.revision}</strong>}
        <span class="badge push">{labels[row.status]}</span>
      </div>
      <small>{row.submittedBy} 送審 · {date(row.submittedAtMicros)}</small>
      {row.reviewer && row.decidedAtMicros && <small>{row.reviewer} 審核 · {date(row.decidedAtMicros)}</small>}
      {row.reason && <p>{row.reason}</p>}
    </article>)}
    {list.cursor && <button onClick={more}>載入更早的審核</button>}</div>
  </section>;
}

const errors: Record<number, string> = {
  401: "登入已失效，請重新登入。", 403: "需要這個專案的獨立審核權限。",
  404: "找不到這份送審紀錄，請重新整理佇列。",
  409: "審核請求有衝突，請重新整理佇列。",
  412: "這份送審已失效或已有決定，請重新整理佇列。",
  422: "請填寫審核理由，避免包含密碼或其他敏感資料。",
};

export function ReviewQueue({ back, registry }: { back: () => void, registry: (name: string) => void }) {
  const queue = useSubmissions();
  const history = useSubmissions();
  const [view, setView] = useState<SkillReview>();
  const [full, setFull] = useState(false);
  const [reason, setReason] = useState("");
  const [confirming, setConfirming] = useState(false);
  const [baseline, setBaseline] = useState<SkillReview["baseline"]>(null);
  const [operation, setOperation] = useState<{ decision: SkillDecision, key: string }>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const current = view?.submission;

  function clear() {
    setView(undefined);
    history.replace();
    setReason("");
    setOperation(undefined);
    setFull(false);
    setConfirming(false);
  }
  async function run(action: () => Promise<void>) {
    setBusy(true);
    setError("");
    try {
      await action();
    } catch (err) {
      const status = err instanceof Failure ? err.status : 0;
      if ([401, 403, 404, 409, 412].includes(status)) {
        clear();
        queue.replace();
      }
      setError(errors[status] ?? "操作尚未確認，請重試或重新整理佇列。");
    } finally {
      setBusy(false);
    }
  }
  async function open(row: SkillSubmission) {
    const [next, rows] = await Promise.all([skillReview(row), submissions(row.name)]);
    clear();
    history.replace(rows);
    setView(next);
    setBaseline(next.baseline);
  }
  function refresh() {
    void run(async () => {
      clear();
      const rows = await submissions();
      queue.replace(rows);
      if (rows.length) await open(rows[0]);
    });
  }
  useEffect(refresh, []);

  function decide(decision: SkillDecision) {
    if (!current?.eligible || (decision === "approve" ? !confirming : !reason.trim())) return;
    void run(async () => {
      const key = operation?.decision === decision ? operation.key : crypto.randomUUID();
      setOperation({ decision, key });
      await decideSkill(current, decision, reason.trim(), key);
      queue.remove(current.id);
      clear();
      await open(current);
    });
  }
  return <div class="skills">
    <header>
      <div><h1>審核佇列</h1><p>核對送審內容與工具權限，並記錄審核決定。</p></div>
      <div class="row">
        <button disabled={busy} onClick={refresh}><RefreshCw/>重新整理</button>
        <button disabled={busy} onClick={back}><ArrowLeft/>返回草稿</button>
      </div>
    </header>
    {error && <div class="warning" role="alert">{error}</div>}
    <fieldset class="skill-workspace" disabled={busy} aria-busy={busy}>
      <div class="stack">
        <section class="card">
          <div class="row"><Inbox/><h2>待審核</h2></div>
          <div class="skill-log">
            {!busy && !error && !queue.rows.length && !queue.cursor && <p>目前沒有待審核的項目。</p>}
            {queue.rows.map(row => <button class="skill-history" key={row.id}
              aria-current={row.id === current?.id ? "true" : undefined} onClick={() => run(() => open(row))}>
              <strong>{row.name} · #{row.revision}</strong><small>{row.version} · {row.submittedBy}</small>
            </button>)}
            {queue.cursor && <button onClick={() => run(() => queue.older())}>載入更多待審核項目</button>}
          </div>
        </section>
        {current && <ReviewHistory list={history} select={row => run(() => open(row))}
          more={() => run(() => history.older(current.name))}/>}
      </div>
      {view && current && <div class="stack">
        <div class="row skill-review-status">
          <span class="badge" role="status">{labels[current.status]}</span>
          {current.status === "approve" && <button onClick={() => registry(current.name)}>查看登錄版本</button>}
          <span>{current.submittedBy} 送審 · {date(current.submittedAtMicros)}</span>
          {view.comparison.base && baseline === "release" && <strong>比較基準 · 已登錄 {view.comparison.base.version}</strong>}
          {(view.comparison.base || full) && <button class="push" onClick={() => run(async () => {
            setView(await skillReview(current, !full));
            setFull(!full);
          })}>{!full ? "顯示全部內容" : baseline === "release" ? "與前一登錄版本比較" : "與上次送審比較"}</button>}
        </div>
        <Changes view={view.comparison}/>
        {current.status === "pending" && <section class="card">
          <h2>審核決定</h2>
          {!current.eligible && <p role="status">作者、修改者與送審人無法審核自己的內容。</p>}
          {confirming ? <div class="skill-confirm">
            <p>確認登錄 <strong>{current.name} · {current.version}</strong>（修訂 #{current.revision}）</p>
            <p>此版本號將永久保留。每次變更都需要新版本與獨立審核。</p>
            <code>{current.digest}</code>
            <div class="row skill-buttons">
              <button onClick={() => setConfirming(false)}>返回審核</button>
              <button class="primary" disabled={!current.eligible} onClick={() => decide("approve")}>
                <CheckCircle2/>確認登錄</button>
            </div>
          </div> : <>
            <label>審核理由<textarea disabled={!current.eligible} maxLength={1024}
              placeholder="要求修改或拒絕時，請說明理由。"
              value={reason} onInput={e => { setReason(e.currentTarget.value); setOperation(undefined); }}/></label>
            <div class="row skill-buttons">
              <button disabled={!current.eligible || !reason.trim()} onClick={() => decide("reject")}>拒絕</button>
              <button disabled={!current.eligible || !reason.trim()} onClick={() => decide("request_changes")}>要求修改</button>
              <button class="primary" disabled={!current.eligible || !!reason.trim()}
                onClick={() => setConfirming(true)}><CheckCircle2/>核准並登錄</button>
            </div>
          </>}
        </section>}
      </div>}
    </fieldset>
  </div>;
}
