import { useState } from "preact/hooks";
import { BookOpen, Library, Inbox, Send, FileJson, GitBranch, Pencil, Plus, Save, Upload } from "lucide-preact";
import { Failure, saveSkill, skillDiff, skillDocument, skillHistory, submissions, submitSkill,
  type SkillComparison, type SkillInput, type SkillPackage, type SkillRevision } from "../api/studio";
import { Changes, ReviewHistory, ReviewQueue, useSubmissions } from "./skill-review";
import { Baseline } from "./skill-baseline";
import { Registry } from "./skill-registry";
import "./skills.css";

const errors: Record<number, string> = {
  401: "登入已失效，請重新登入。", 403: "需要這個專案的作者權限。",
  404: "找不到草稿或 Git 來源，請確認專案和名稱。",
  409: "草稿名稱或版本衝突。請確認名稱，已登錄的版本號無法重用。",
  412: "草稿已有新修訂。請先保留自己的修改，再重新開啟草稿比對。",
  413: "套件必須小於或等於 128 KiB。",
  422: "套件未通過驗證。請確認版本、參照檔、工具宣告和檔案內容。",
  503: "目前無法讀取來源或儲存修訂，請稍後重試。",
};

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
  const [reviewing, setReviewing] = useState(false);
  const [registry, setRegistry] = useState<string>();
  const reviews = useSubmissions();
  const [submitKey, setSubmitKey] = useState("");
  const [stale, setStale] = useState(false);
  const head = history[0];
  function reset() {
    setView(undefined);
    setHistory([]);
    reviews.replace();
    setSubmitKey("");
    setStale(false);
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
      if (status === 412) setStale(true);
      setError(errors[status] ?? "操作尚未確認，請重試。");
    } finally {
      setBusy(false);
    }
  }
  async function open(skill: string) {
    const rows = await skillHistory(skill);
    if (!rows.length) throw new Failure(404);
    const [next, submitted] = await Promise.all([skillDiff(rows[0], rows[1]), submissions(skill)]);
    reset();
    setName(skill);
    setHistory(rows);
    reviews.replace(submitted);
    setMore(rows.length === 50);
    setView(next);
    window.scrollTo(0, 0);
  }
  async function older() {
    const page = await skillHistory(head.name, history.at(-1)?.revision);
    setHistory(history.concat(page));
    setMore(page.length === 50);
    return page;
  }
  async function compare(row: SkillRevision, base?: SkillRevision) {
    try {
      setView(await skillDiff(row, base));
    } catch (err) {
      setView(undefined);
      throw err;
    }
  }
  function submit() {
    void run(async () => {
      const key = submitKey || crypto.randomUUID();
      setSubmitKey(key);
      try {
        await submitSkill(head, key);
      } catch (err) {
        if (!(err instanceof Failure) || err.status !== 409) throw err;
        // Another author may already have submitted this exact draft.
      }
      await open(head.name);
    });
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
  if (registry !== undefined) return <Registry initial={registry} back={() => setRegistry(undefined)}/>;
  if (reviewing) return <ReviewQueue back={() => setReviewing(false)}
    registry={skill => { setReviewing(false); setRegistry(skill); }}/>;
  return <div class="skills">
    <header>
      <div><h1>Skill 草稿</h1><p>匯入、編輯與比較專案內的私有修訂。</p></div>
      <div class="row skill-buttons">
        {!edit && <button disabled={busy} onClick={() => { setRegistry(head?.name ?? name.trim()); reset(); }}>
          <Library/>版本登錄庫</button>}
        {!edit && <button disabled={busy} onClick={() => { reset(); setReviewing(true); }}><Inbox/>審核佇列</button>}
        {head && <button disabled={busy} onClick={reset}><Plus/>新增草稿</button>}
      </div>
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
        {head && !edit && reviews.rows.length > 0 && <ReviewHistory list={reviews}
          more={() => run(() => reviews.older(head.name))}/>}
        {head && !edit && <section class="card">
          <h2>修訂紀錄</h2>
          <div class="skill-log">{history.map(row => <button class="skill-history" key={row.revision}
            aria-current={row.revision === view?.target.revision ? "true" : undefined}
            onClick={() => run(async () => {
              const prior = history.find(r => r.revision < row.revision);
              await compare(row, !prior && more ? (await older())[0] : prior);
            })}>
            <strong>#{row.revision} · {row.version}</strong>
            <small>{row.source.split(":")[0]} · {row.author}</small>
          </button>)}
          {more && <button onClick={() => run(async () => { await older(); })}>載入更早的修訂</button>}</div>
        </section>}
      </div>
      {edit ? <section class="card">
        <h2>編輯 {head.name} · #{head.revision}</h2>
        {reviews.rows[0]?.status === "approve" && <p>已登錄的版本無法覆寫，請為本次變更新增版本號。</p>}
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
        <Baseline view={view} rows={history} more={more} choose={base => run(() => compare(view.target, base))}/>
        <div class="row skill-buttons">
          {view.target.revision === head.revision && <button
            onClick={() => run(async () => modify(await skillDocument(head)))}><Pencil/>編輯草稿</button>}
          {view.target.revision === head.revision && <button class="primary"
            disabled={stale || reviews.rows[0]?.revision === head.revision} onClick={submit}>
            <Send/>{reviews.rows[0]?.revision === head.revision ? "已送審" : "送交審核"}
          </button>}
        </div>
        <Changes view={view}/>
      </div> : head ? <section class="card">請從修訂紀錄重新選擇修訂。</section> : <section class="card skill-guide">
        <span class="tile"><BookOpen/></span>
        <h2>準備第一份修訂</h2>
        <p>選擇包含 SKILL.md、參照檔和工具權限的 JSON 套件，大小上限為 128 KiB。</p>
        <p>使用 Git 時，請輸入管理員設定的來源別名。系統會從目前的 commit 讀取根目錄的 skill.json。</p>
        <p>通過驗證後，套件只會儲存為私有草稿。審核前無法發布或執行。</p>
      </section>}
    </fieldset>
  </div>;
}
