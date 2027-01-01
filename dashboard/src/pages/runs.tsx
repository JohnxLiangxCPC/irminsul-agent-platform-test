import { useState } from "preact/hooks";
import { Search } from "lucide-preact";
import { validReference } from "../api/studio";
import { Privacy } from "../components/privacy";
import { RunPanel } from "../components/run";

export function Runs({ id, sessions }: { id?: string; sessions: boolean }) {
  return <>
    <TaskLookup key={id} id={id}/>
    {sessions && <Privacy/>}
  </>;
}

function TaskLookup({ id }: { id?: string }) {
  const [query, setQuery] = useState(id ?? "");
  const [attempt, setAttempt] = useState(0);
  return <>
    <header><div><h1>Runs</h1><p>查詢你在沙盒中提交的任務與執行紀錄。</p></div></header>
    <form class="row lookup" onSubmit={e => {
      e.preventDefault();
      if (!validReference(query.trim())) return;
      location.hash = "runs/" + query.trim();
      setAttempt(n => n + 1);
    }}>
      <input aria-label="平台任務 ID 或 Run ID" value={query} placeholder="平台任務 ID 或 Run ID"
        onInput={e => setQuery(e.currentTarget.value)} maxLength={128} required/>
      <button class="primary" disabled={!validReference(query.trim())}><Search/>查詢</button>
    </form>
    {id ? <RunPanel id={id} key={id + "/" + attempt}/> :
      <section class="card notice"><Search/><h2>以識別碼查詢任務</h2>
        <p>從 <a href="#playground">Playground</a> 提交任務後，即可查看執行步驟、結果與費用狀態。</p>
      </section>}
  </>;
}
