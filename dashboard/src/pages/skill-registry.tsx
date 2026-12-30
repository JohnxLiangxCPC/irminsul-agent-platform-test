import { useEffect, useState } from "preact/hooks";
import { ArrowLeft, Library, Search, ShieldCheck } from "lucide-preact";
import { Failure, skillVersion, skillVersions, type SkillRelease, type SkillReleaseDetail } from "../api/studio";
import { Changes } from "./skill-review";

const errors: Record<number, string> = {
  401: "登入已失效，請重新登入。", 403: "需要這個專案的作者、審核者或發布者權限。",
  404: "找不到此版本，請確認 Skill 名稱後重新查詢。",
  409: "版本與登錄紀錄不符，請重新查詢。",
};

export function Registry({ initial, back }: { initial: string, back: () => void }) {
  const [name, setName] = useState(initial);
  const [rows, setRows] = useState<SkillRelease[]>([]);
  const [cursor, setCursor] = useState<number>();
  const [view, setView] = useState<SkillReleaseDetail>();
  const [full, setFull] = useState(false);
  const [searched, setSearched] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  async function run(action: () => Promise<void>) {
    setBusy(true);
    setError("");
    try {
      await action();
    } catch (err) {
      const status = err instanceof Failure ? err.status : 0;
      setView(undefined);
      setRows([]);
      setSearched("");
      setCursor(undefined);
      setError(errors[status] ?? "無法驗證或讀取版本，請稍後再試。");
    } finally {
      setBusy(false);
    }
  }
  async function open(row: SkillRelease, all = false) {
    setView(await skillVersion(row, all));
    setFull(all);
  }
  function lookup(skill: string, before?: number) {
    void run(async () => {
      const page = await skillVersions(skill, before);
      setRows(before ? rows.concat(page) : page);
      setCursor(page.length === 50 ? page.at(-1)?.revision : undefined);
      setSearched(skill);
      if (!before) {
        setView(undefined);
        if (page.length) await open(page[0]);
      }
    });
  }
  useEffect(() => { if (initial) lookup(initial); }, []);
  const current = view?.release;
  return <div class="skills">
    <header>
      <div><h1>版本登錄庫</h1><p>查閱專案中通過獨立審核的 Skill 版本與變更紀錄。</p></div>
      <button disabled={busy} onClick={back}><ArrowLeft/>返回草稿</button>
    </header>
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
        {rows.length > 0 && <section class="card" aria-label="版本紀錄">
          <h2>{searched}</h2>
          <div class="skill-log">{rows.map(row => <button key={row.id} class="skill-history release-row"
            aria-current={row.id === current?.id ? "true" : undefined} onClick={() => run(() => open(row))}>
            <strong>{row.version}</strong><small>#{row.revision}</small>
            <span>{row.changeSummary}</span>
          </button>)}
          {cursor && <button onClick={() => lookup(searched, cursor)}>載入更早的版本</button>}</div>
        </section>}
      </div>
      {current && view ? <div class="stack">
        <section class="card release-meta">
          <div class="row skill-review-status">
            <span class="badge compatible"><ShieldCheck/>已登錄</span>
            <span>{current.reviewer} 核准 · {new Date(current.admittedAtMicros / 1000).toLocaleString("zh-TW")}</span>
            {(full || view.comparison.base) && <button class="push" onClick={() => run(() => open(current, !full))}>
              {full ? "與前一登錄版本比較" : "顯示全部內容"}</button>}
          </div>
          <small>登錄識別碼　<code>{current.id}</code></small>
        </section>
        <Changes view={view.comparison}/>
      </div> : !busy && !error && <section class="card skill-guide">
        <span class="tile"><Library/></span>
        <h2>{searched ? searched + " 尚無可用版本" : "輸入 Skill 名稱查詢"}</h2>
        <p>審核者核准並登錄後，即可查閱完整內容、工具權限與版本差異。</p>
      </section>}
    </fieldset>
  </div>;
}
