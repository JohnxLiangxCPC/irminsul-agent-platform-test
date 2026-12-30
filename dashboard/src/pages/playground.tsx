import { useEffect, useRef, useState } from "preact/hooks";
import { ArrowRight, Box, FlaskConical, LockKeyhole, MessageSquareText, Play, Plus, RefreshCw } from "lucide-preact";
import { Failure, openPreview, startSession, submitTask, validReference, version } from "../api/studio";
import type { ReadVersionResponse, SessionHandle } from "@irminsul/sdk/studio";
import { problem, RunPanel } from "../components/run";

const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const keys = () => ({ preview: crypto.randomUUID(), submit: crypto.randomUUID() });

function Candidate({ id, task }: { id: string; task?: string }) {
  const [pin, setPin] = useState<ReadVersionResponse>();
  const [error, setError] = useState("");
  const [input, setInput] = useState("Summarize PR 123.");
  const [busy, setBusy] = useState(false);
  const operation = useRef(keys());
  const [session, setSession] = useState<SessionHandle>();
  const create = useRef(crypto.randomUUID());

  async function toggle() {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      setSession(session ? undefined : await startSession(id, create.current));
      operation.current = keys();
      create.current = crypto.randomUUID();
    } catch { setError("目前無法驗證工作階段。可繼續使用單次任務。"); }
    finally { setBusy(false); }
  }

  async function load() {
    setError("");
    try {
      if (!uuid.test(id)) throw new Failure(404);
      const data = await version(id);
      if (data.version_id !== id) throw new Failure(502);
      setPin(data);
    } catch (err) { setError(problem(err)); }
  }
  useEffect(() => { void load(); }, [id]);

  async function submit() {
    if (busy || !pin || task || !input.trim()) return;
    const original = location.hash;
    setError("");
    setBusy(true);
    try {
      const handle = await openPreview(id, operation.current.preview);
      if (handle.versionId !== id || handle.definitionDigest !== pin.digest) throw new Failure(502);
      if (original !== location.hash) return;
      const receipt = await submitTask(handle.previewId, input, operation.current.submit, session);
      if (receipt.previewId !== handle.previewId || receipt.versionId !== id ||
        receipt.definitionDigest !== pin.digest || !validReference(receipt.platformTaskId)) throw new Failure(502);
      operation.current = keys();
      if (original === location.hash) location.hash = "playground/" + id + "/" + receipt.platformTaskId;
    } catch (err) { setError(problem(err)); }
    finally { setBusy(false); }
  }

  if (!pin) return <section class="card notice" role="status">{error ?
    <><p>{error}</p><button onClick={load}><RefreshCw/>重試</button></> : "載入固定版本…"}</section>;
  const agent = pin.content.agent;
  const oversized = new TextEncoder().encode(input).length > 65536;
  return <div class="columns playground">
    <div class="stack">
      <section class="card pinned">
        <div class="row"><Box/><h2>{agent.metadata.name}</h2><span class="badge push">v{pin.version}</span></div>
        <p>{agent.spec.model.alias} · {agent.spec.tools?.map(t => t.name).join(", ") || "無工具"}</p>
        <div class="hint"><LockKeyhole/>{session ? "工作階段 " + session.sessionId.slice(0, 8) : "單次任務記憶"}</div>
        {agent.spec.memory?.mode === "session" && <div class="memory">
          <p>啟用後，這個版本可在沙盒中取用最多 6 組核准的問答。閒置 24 小時或建立滿 7 天後失效。</p>
          {!task && <button disabled={busy} onClick={toggle}>{session ? "改用單次任務" : "啟用工作階段記憶"}</button>}
          <p>切換頁面會停止沿用記憶。可至 <a href="#runs">Runs</a> 重設或刪除。</p>
        </div>}
        {pin.content.skillPins?.map(skill => <p key={skill.releaseId}>私有 Skill · {skill.name} · {skill.version}</p>)}
        <small>固定版本 ID</small><code>{id}</code>
        <small>版本摘要</small><code>{pin.digest}</code>
      </section>
      {task ? <a class="button primary" href={"#playground/" + id}><Plus/>新增任務</a> :
        <form class="card compose" onSubmit={e => { e.preventDefault(); void submit(); }}>
          <label>任務內容
            <textarea disabled={busy} value={input} rows={5} required onInput={e => {
              operation.current = keys();
              setError("");
              setInput(e.currentTarget.value);
            }}/>
          </label>
          {oversized && <p role="alert">內容上限為 64 KiB。</p>}
          {error && <p role="alert" class="warning">{error}</p>}
          <button class="primary" disabled={busy || oversized || !input.trim()}><Play/>{busy ? "提交中…" : "執行任務"}</button>
        </form>}
    </div>
    {task ? <RunPanel key={task} id={task} pinned={pin}/> :
      <section class="card notice"><MessageSquareText/><h2>等待執行</h2>
        <p>送出後，這裡會顯示執行步驟與結果。</p>
      </section>}
  </div>;
}

export function Playground({ id, task }: { id?: string; task?: string }) {
  const [query, setQuery] = useState("");
  return <>
    <header>
      <div><h1>Playground</h1><p>在受限的沙盒中測試已核准的代理版本。</p></div>
      {id && <a class="button" href="#playground">切換版本</a>}
    </header>
    <div class="sandbox row"><FlaskConical/>私人沙盒 · 模擬閘道 · 僅限已核准的預覽</div>
    {id ? <Candidate key={id} id={id} task={task}/> :
      <form class="card" onSubmit={e => {
        e.preventDefault();
        if (uuid.test(query.trim())) location.hash = "playground/" + query.trim().toLowerCase();
      }}>
        <div class="row"><Box/><h2>載入固定版本</h2></div>
        <p>從 <a href="#builder">Agent Builder</a> 開啟已凍結的版本，或輸入版本 ID。</p>
        <div class="row lookup">
          <input aria-label="版本 ID" value={query} placeholder="版本 ID" required maxLength={36}
            onInput={e => setQuery(e.currentTarget.value)}/>
          <button class="primary" disabled={!uuid.test(query.trim())}>載入版本<ArrowRight/></button>
        </div>
      </form>}
  </>;
}
