import { useEffect, useRef, useState } from "preact/hooks";
import { ArrowRight, History, Search, X } from "lucide-preact";
import type { DraftChange, ReadVersionResponse } from "@irminsul/sdk/studio";
import { draftHistory, Failure, loadDraft, uuid, version } from "../api/studio";

const actions = {
  draft_created: "建立草稿", draft_updated: "更新草稿", draft_deleted: "刪除草稿", version_frozen: "凍結版本",
};
const fields: Record<string, string> = {
  model: "模型", instructions: "代理指令", tools: "工具", limits: "執行限制",
  memory: "記憶", skills: "公開能力", skillBindings: "私有 Skill",
};

type Props = {
  id?: string;
  disabled?: boolean;
  unsaved?: boolean;
  openDraft?: (draft: Awaited<ReturnType<typeof loadDraft>>) => void;
};

export function AgentHistory(props: Props) {
  const [visible, setVisible] = useState(false);
  return <>
    <button disabled={props.disabled} onClick={() => setVisible(true)}>
      <History/>{props.openDraft ? "開啟與歷史" : "查詢變更紀錄"}
    </button>
    {visible && <Lookup {...props} close={() => setVisible(false)}/>}
  </>;
}

function Lookup({ id, unsaved, openDraft, close }: Props & { close: () => void }) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [input, setInput] = useState(id ?? "");
  const [changes, setChanges] = useState<DraftChange[]>([]);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [confirming, setConfirming] = useState(false);
  const agent = input.trim().toLowerCase();

  useEffect(() => {
    const modal = dialog.current!;
    modal.showModal();
    if (id && uuid.test(id)) void search();
    const dismiss = () => modal.close();
    window.addEventListener("hashchange", dismiss);
    return () => window.removeEventListener("hashchange", dismiss);
  }, []);

  async function search(edit = false) {
    if (busy || !uuid.test(agent)) return;
    setBusy(true);
    setError("");
    setConfirming(false);
    try {
      if (edit && openDraft) {
        const draft = await loadDraft(agent);
        if (dialog.current?.open) openDraft(draft);
      } else {
        setChanges([]);
        setChanges(await draftHistory(agent));
      }
    } catch (err) {
      const code = err instanceof Failure ? err.status : 0;
      setError(code === 401 || code === 403 ? "無法存取，請確認登入狀態與專案權限。" :
        code === 404 ? (edit ? "草稿已不存在，請重新查詢。" : "查無可讀取的變更紀錄。") :
        code === 412 ? "草稿已變更，請重新查詢。" : "無法確認資料，請稍後再試。");
    } finally { setBusy(false); }
  }

  return <dialog class="agent-history" ref={dialog} aria-labelledby="history-title" onClose={close}>
    <div class="row"><History/><h2 id="history-title">Agent 變更紀錄</h2>
      <button class="push" aria-label="關閉紀錄" onClick={() => dialog.current?.close()}><X/></button>
    </div>
    <form onSubmit={e => { e.preventDefault(); void search(); }}>
      <label>Agent ID
        <input autoFocus value={input} placeholder="輸入 Agent UUID" disabled={busy} spellcheck={false}
          onInput={e => {
            setInput(e.currentTarget.value);
            setError("");
            setChanges([]);
            setConfirming(false);
          }}/>
      </label>
      <button disabled={!uuid.test(agent) || busy}><Search/>查詢</button>
    </form>
    {agent && !uuid.test(agent) && <p role="alert">請輸入完整的 Agent UUID。</p>}
    {busy && <p role="status">讀取中…</p>}
    {error && <p role="alert" class="warning">{error}</p>}
    {changes.length > 0 && <>
      <div class="row current-draft">
        {changes[0].action === "draft_deleted" ? <strong>草稿已刪除</strong> :
          <><strong>目前草稿 · r{changes[0].revision}</strong>
            {openDraft && !confirming && <button disabled={busy} onClick={() => unsaved ? setConfirming(true) : void search(true)}>
              開啟草稿<ArrowRight/>
            </button>}
          </>}
        {!openDraft && <small>目錄無法使用，僅供查閱。</small>}
      </div>
      {confirming && <div class="warning">
        <p>開啟草稿會捨棄編輯器內尚未儲存的修改。</p>
        <div class="row">
          <button onClick={() => setConfirming(false)}>取消</button>
          <button onClick={() => void search(true)}>捨棄修改並開啟</button>
        </div>
      </div>}
      <ol aria-label="變更紀錄">
        {changes.map(change => <li key={change.event_id}>
          <div class="row"><strong>{actions[change.action]}</strong><span class="badge">r{change.revision}</span></div>
          <p>{change.actor_id} · {new Date(change.recorded_at_micros / 1000).toLocaleString("zh-TW", { hour12: false })}</p>
          {change.changed_fields.length > 0 && <small>{change.changed_fields.map(key => fields[key] ?? key).join("、")}</small>}
          {change.version_id && <Frozen agent={agent} id={change.version_id} preview={!!openDraft} close={close}/>}
        </li>)}
      </ol>
    </>}
  </dialog>;
}

function Frozen({ agent, id, preview, close }: { agent: string; id: string; preview: boolean; close: () => void }) {
  const [pin, setPin] = useState<ReadVersionResponse>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState(false);

  async function inspect() {
    setError(false);
    setBusy(true);
    try { setPin(await version(id, agent)); }
    catch { setError(true); }
    finally { setBusy(false); }
  }

  return <div class="history-version">
    {pin ? <>
      <strong>{pin.content.agent.metadata.name} · v{pin.version}</strong>
      <p>{pin.content.agent.spec.model.alias}</p>
      <code>{id}</code><code>{pin.digest}</code>
      <details>
        <summary>凍結的代理指令、工具與公開能力</summary>
        <p>{pin.content.agent.spec.instructions}</p>
        <p>{pin.content.agent.spec.tools?.map(t => t.namespace + "/" + t.name).join("、") || "無工具"}</p>
        <p>公開能力 · {pin.content.agent.spec.skills?.join("、") || "無"}</p>
      </details>
      {preview && <a href={"#playground/" + id} onClick={close}>在 Playground 開啟 v{pin.version} →</a>}
    </> : <button disabled={busy} onClick={inspect}>{busy ? "讀取中…" : "檢視版本"}</button>}
    {error && <p role="alert">無法確認此版本，請重新檢視。</p>}
  </div>;
}
