import { useState } from "preact/hooks";
import { ArrowRight, BookOpen, CheckCircle2, FileJson, GitBranch, Pencil, Plus, Save, Upload } from "lucide-preact";
import { Failure, saveSkill, skillDiff, skillDocument, skillHistory,
  type SkillComparison, type SkillInput, type SkillPackage, type SkillRevision } from "../api/studio";
import "./skills.css";

const errors: Record<number, string> = {
  401: "登入已失效，請重新登入。", 403: "需要這個專案的作者權限。",
  404: "找不到草稿或 Git 來源，請確認專案和名稱。",
  409: "草稿已存在或名稱不符，請開啟同名草稿後再匯入。",
  412: "草稿已有新修訂。請先保留自己的修改，再重新開啟草稿比對。",
  413: "套件必須小於或等於 128 KiB。",
  422: "套件未通過驗證。請確認版本、參照檔、工具宣告和檔案內容。",
  503: "目前無法讀取來源或儲存修訂，請稍後重試。",
};

function Changes({ view }: { view: SkillComparison }) {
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

export function Skills() {
  const [name, setName] = useState("");
  const [mode, setMode] = useState<"file" | "git">("file");
  const [input, setInput] = useState<SkillInput>();
  const [history, setHistory] = useState<SkillRevision[]>([]);
  const [more, setMore] = useState(false);
  const [view, setView] = useState<SkillComparison>();
  const [edit, setEdit] = useState<SkillPackage>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [operation, setOperation] = useState("");
  const head = history[0];
  function reset() {
    setView(undefined);
    setHistory([]);
    setInput(undefined);
    setEdit(undefined);
    setError("");
    setOperation("");
    setName("");
    setMore(false);
  }
  async function run(action: () => Promise<void>) {
    setBusy(true);
    setError("");
    try {
      await action();
    } catch (err) {
      const status = err instanceof Failure ? err.status : 0;
      if (status === 401 || status === 403) reset();
      setError(errors[status] ?? "操作尚未確認，請重試。");
    } finally {
      setBusy(false);
    }
  }
  async function open(skill: string) {
    const rows = await skillHistory(skill);
    if (!rows.length) throw new Failure(404);
    const next = await skillDiff(rows[0], rows[1]?.revision);
    reset();
    setName(skill);
    setHistory(rows);
    setMore(rows.length === 50);
    setView(next);
    window.scrollTo(0, 0);
  }
  function save(value: SkillInput) {
    void run(async () => {
      const key = operation || crypto.randomUUID();
      setOperation(key);
      const result = await saveSkill(value, key, head);
      await open(result.name);
    });
  }
  function modify(value: SkillPackage) {
    setEdit(value);
    setOperation("");
  }
  return <div class="skills">
    <header>
      <div><h1>Skill 草稿</h1><p>匯入、編輯與比較專案內的私有修訂。</p></div>
      {head && <button disabled={busy} onClick={reset}><Plus/>新增草稿</button>}
    </header>
    {error && <div class="warning" role="alert">{error}</div>}
    <fieldset class={"skill-workspace" + (head ? " has-draft" : "")} disabled={busy} aria-busy={busy}>
      <div class="stack">
        <section class="card">
          <div class="row"><BookOpen/><h2>開啟草稿</h2></div>
          <form class="skill-open" onSubmit={e => { e.preventDefault(); void run(() => open(name.trim())); }}>
            <input aria-label="草稿名稱" required value={name} placeholder="code-review"
              onInput={e => setName(e.currentTarget.value)}/>
            <button>開啟</button>
          </form>
        </section>
        {!edit && <section class="card" key={head ? head.name + "-" + head.revision : "new"}>
          <h2>{head ? "匯入新修訂" : "匯入套件"}</h2>
          {head && <p>{head.name} · 目前為 #{head.revision}</p>}
          <div class="skill-mode">
            {(["file","git"] as const).map(m => <button key={m} aria-pressed={mode === m}
              onClick={() => { if (mode === m) return; setMode(m); setInput(undefined); setOperation(""); }}>
              {m === "file" ? <><FileJson/>JSON 檔案</> : <><GitBranch/>Git 來源</>}
            </button>)}
          </div>
          {mode === "file" ? <label>選擇套件
            <input type="file" accept=".json,application/json" onChange={e => {
              const file = e.currentTarget.files?.[0];
              setInput(file && { file });
              setOperation("");
            }}/>
          </label> : <label>專案來源別名
            <input placeholder="review" autoComplete="off" onInput={e => {
              const source = e.currentTarget.value.trim();
              setInput(source ? { source } : undefined);
              setOperation("");
            }}/>
          </label>}
          <button class="primary skill-save" disabled={!input} onClick={() => input && save(input)}>
            <Upload/>{head ? "驗證並新增修訂" : "驗證並建立草稿"}
          </button>
        </section>}
        {head && !edit && <section class="card">
          <h2>修訂紀錄</h2>
          <div class="skill-log">{history.map(row => <button class="skill-history" key={row.revision}
            aria-current={row.revision === view?.target.revision ? "true" : undefined}
            onClick={() => run(async () => setView(await skillDiff(row, row.revision > 1 ? row.revision - 1 : undefined)))}>
            <strong>#{row.revision} · {row.version}</strong>
            <small>{row.source.split(":")[0]} · {row.author}</small>
          </button>)}
          {more && <button onClick={() => run(async () => {
            const older = await skillHistory(head.name, history.at(-1)?.revision);
            setHistory(history.concat(older));
            setMore(older.length === 50);
          })}>載入更早的修訂</button>}</div>
        </section>}
      </div>
      {edit ? <section class="card">
        <h2>編輯 {head.name} · #{head.revision}</h2>
        <label>版本<input value={edit.metadata.version} onInput={e =>
          modify({ ...edit, metadata: { ...edit.metadata, version: e.currentTarget.value } })}/></label>
        <label>變更說明<textarea rows={2} value={edit.metadata.changeSummary} onInput={e =>
          modify({ ...edit, metadata: { ...edit.metadata, changeSummary: e.currentTarget.value } })}/></label>
        {edit.files.map((file, i) => <label key={file.path}>{file.path}
          <textarea rows={7} value={file.content} onInput={e => {
            const files = edit.files.slice();
            files[i] = { ...file, content: e.currentTarget.value };
            modify({ ...edit, files });
          }}/>
        </label>)}
        <div class="row skill-buttons">
          <button onClick={() => { setEdit(undefined); setOperation(""); }}>取消</button>
          <button class="primary" onClick={() => save({ edited: edit })}><Save/>儲存修訂</button>
        </div>
      </section> : view ? <div class="stack">
        <div class="row skill-buttons">
          {view.target.revision > 1 && <button onClick={() => run(async () =>
            setView(await skillDiff(view.target, view.base ? undefined : view.target.revision - 1)))}>
            {view.base ? "顯示全部內容" : "與前一修訂比較"}
          </button>}
          {view.target.revision === head.revision && <button class="primary"
            onClick={() => run(async () => modify(await skillDocument(head)))}><Pencil/>編輯草稿</button>}
        </div>
        <Changes view={view}/>
      </div> : <section class="card skill-guide">
        <span class="tile"><BookOpen/></span>
        <h2>準備第一份修訂</h2>
        <p>選擇包含 SKILL.md、參照檔和工具權限的 JSON 套件，大小上限為 128 KiB。</p>
        <p>使用 Git 時，請輸入管理員設定的來源別名。系統會從目前的 commit 讀取根目錄的 skill.json。</p>
        <p>通過驗證後，套件只會儲存為私有草稿。審核前無法發布或執行。</p>
      </section>}
    </fieldset>
  </div>;
}
