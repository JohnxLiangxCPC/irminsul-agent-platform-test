import { useEffect, useState } from "preact/hooks";
import { ArrowLeft, FileSearch, Library, Search, ShieldCheck } from "lucide-preact";
import { Failure, skillImpact, type SkillImpact, skillVersion, skillVersions, type SkillRelease, type SkillReleaseDetail } from "../api/studio";
import { Audit, Impact, Notices, Revoke } from "./skill-governance";
import { Baseline } from "./skill-baseline";
import { Changes } from "./skill-review";

const errors: Record<number, string> = {
  401: "登入已失效，請重新登入。", 403: "需要這個專案的作者、審核者、發布者或維護者權限。",
  404: "找不到此版本，請確認 Skill 名稱後重新查詢。",
  409: "版本與登錄紀錄不符，請重新查詢。",
};

export function Registry({ initial, back }: { initial: string, back: () => void }) {
  const [name, setName] = useState(initial);
  const [rows, setRows] = useState<SkillRelease[]>([]);
  const [cursor, setCursor] = useState<number>();
  const [view, setView] = useState<SkillReleaseDetail>();
  const [searched, setSearched] = useState("");
  const [auditing, setAuditing] = useState(false);
  const [impact, setImpact] = useState<SkillImpact>();
  const [receipt, setReceipt] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  async function run(action: () => Promise<void>) {
    setBusy(true);
    setReceipt("");
    setError("");
    try {
      await action();
    } catch (err) {
      const status = err instanceof Failure ? err.status : 0;
      setView(undefined);
      setImpact(undefined);
      setRows([]);
      setSearched("");
      setCursor(undefined);
      setError(errors[status] ?? "無法驗證或讀取版本，請稍後再試。");
    } finally {
      setBusy(false);
    }
  }
  async function open(row: SkillRelease, base?: SkillRelease) {
    const [detail, affected] = await Promise.all([skillVersion(row, base), skillImpact(row.name, row.version)]);
    if (affected.releaseId !== row.id || affected.revocationId) throw new Failure(409);
    setImpact(affected);
    setView(detail);
  }
  async function load(skill: string, before?: number) {
    const page = await skillVersions(skill, before);
    setRows(before ? rows.concat(page) : page);
    setCursor(page.length === 50 ? page.at(-1)?.revision : undefined);
    return page;
  }
  function lookup(skill: string) {
    void run(async () => {
      setView(undefined);
      const page = await load(skill);
      setSearched(skill);
      if (page.length) await open(page[0], page[1]);
    });
  }
  useEffect(() => { if (initial) lookup(initial); }, []);
  function closed(id?: string) {
    setView(undefined);
    setRows([]);
    setCursor(undefined);
    setImpact(undefined);
    setSearched("");
    setReceipt(id ?? "");
    setError(id === "" ? "無法確認版本狀態或權限，請重新查詢。" : "");
  }
  const current = view?.release;
  if (auditing) return <Audit initial={name.trim()} back={() => setAuditing(false)}/>;
  return <div class="skills">
    <header>
      <div><h1>版本登錄庫</h1><p>查閱專案中通過獨立審核的 Skill 版本與變更紀錄。</p></div>
      <div class="row skill-buttons">
        <button disabled={busy} onClick={() => { closed(); setAuditing(true); }}><FileSearch/>稽核搜尋</button>
        <button disabled={busy} onClick={back}><ArrowLeft/>返回草稿</button>
      </div>
    </header>
    {receipt && <section class="card skill-evidence revocation-receipt" role="status">
      <h2>已永久撤銷版本</h2><small>事件　<code>{receipt}</code></small>
    </section>}
    {error && <div class="warning" role="alert">{error}</div>}
    <fieldset class="skill-workspace" disabled={busy} aria-busy={busy}>
      <div class="stack">
        <section class="card">
          <div class="row"><Library/><h2>查詢版本</h2></div>
          <form class="skill-open" onSubmit={e => { e.preventDefault(); lookup(name.trim()); }}>
            <input aria-label="Skill 名稱" required placeholder="code-review" value={name}
              onInput={e => setName(e.currentTarget.value)}/>
            <button disabled={!name.trim()}><Search/>查詢</button>
          </form>
        </section>
        <Notices/>
        {rows.length > 0 && <section class="card" aria-label="版本紀錄">
          <h2>{searched}</h2>
          <div class="skill-log">{rows.map(row => <button key={row.id} class="skill-history release-row"
            aria-current={row.id === current?.id ? "true" : undefined} onClick={() => run(async () => {
              const prior = rows.find(r => r.revision < row.revision);
              await open(row, !prior && cursor ? (await load(searched, cursor))[0] : prior);
            })}>
            <strong>{row.version}</strong><small>#{row.revision}</small>
            <span>{row.changeSummary}</span>
          </button>)}
          {cursor && <button onClick={() => run(async () => { await load(searched, cursor); })}>載入更早的版本</button>}</div>
        </section>}
      </div>
      {current && view ? <div class="stack">
        <section class="card release-meta">
          <div class="row skill-review-status">
            <span class="badge compatible"><ShieldCheck/>已登錄</span>
            <span>{current.reviewer} 核准 · {new Date(current.admittedAtMicros / 1000).toLocaleString("zh-TW")}</span>
          </div>
          <small>登錄識別碼　<code>{current.id}</code></small>
          <Baseline registry view={view.comparison} rows={rows} more={!!cursor}
            choose={base => run(() => open(current, base))}/>
        </section>
        {impact && <section key={current.id} class="card skill-impact">
          <Impact key={view.comparison.base?.revision} target={current} page={impact} more={setImpact} invalidate={() => closed("")} lock={setBusy}/>
          {impact.canRevoke && <Revoke row={current} done={closed} lock={setBusy}/>}
        </section>}
        <Changes view={view.comparison}/>
      </div> : !busy && !error && <section class="card skill-guide">
        <span class="tile"><Library/></span>
        <h2>{searched ? searched + " 尚無可用版本" : "輸入 Skill 名稱查詢"}</h2>
        <p>審核者核准並登錄後，即可查閱完整內容、工具權限與版本差異。</p>
      </section>}
    </fieldset>
  </div>;
}
