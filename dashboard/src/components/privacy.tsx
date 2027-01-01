import { useEffect, useRef, useState } from "preact/hooks";
import { LockKeyhole, RefreshCw, RotateCcw, Search, Trash2 } from "lucide-preact";
import type { DeletionReceipt, SessionSummary } from "@irminsul/sdk/studio";
import { Failure, invalidate, listSessions, readDeletion, uuid } from "../api/studio";

function problem(err: unknown) {
  switch (err instanceof Failure && err.status) {
    case 401: case 403: return "無法存取，請確認登入狀態與沙盒權限。";
    case 404: return "找不到相符的工作階段或收據，請確認兩個識別碼。";
    case 502: return "無法核對清理收據，請重新查詢。";
    default: return "無法確認結果，請更新清單或重新查詢收據。";
  }
}

type SessionProps = {
  item: SessionSummary;
  change: (item: SessionSummary, forget: boolean, key: string) => void;
  check: (session: string, receipt: string) => void;
};

function Session({ item, change, check }: SessionProps) {
  const keys = useRef({ reset: crypto.randomUUID(), forget: crypto.randomUUID() });
  const { sessionId, receipt } = item;
  return <article class="memory">
    <div class="row">
      <strong>工作階段 · 第 {item.generation} 代</strong>
      <span class="badge">{item.active ? "有效至 " + new Date(item.expiresAt * 1000).toLocaleString() : "已停用"}</span>
    </div>
    <p>工作階段 ID <code>{sessionId}</code></p>
    <p>版本 ID <code>{item.versionId}</code></p>
    {receipt && <p>收據 ID · {item.erased ? "已清除" : "等待清理"} <code>{receipt}</code></p>}
    <div class="row controls">
      {receipt && <button onClick={() => check(sessionId, receipt)}><Search/>查詢此收據</button>}
      {item.active && <>
        <button onClick={() => change(item, false, keys.current.reset)}><RotateCcw/>重設記憶</button>
        <button onClick={() => change(item, true, keys.current.forget)}><Trash2/>刪除工作階段</button>
      </>}
    </div>
  </article>;
}

export function Privacy() {
  const [items, setItems] = useState<SessionSummary[]>();
  const [listError, setListError] = useState("");
  const [busy, setBusy] = useState(false);
  const [session, setSession] = useState("");
  const [receipt, setReceipt] = useState("");
  // The list can surface an older pending marker. Keep each returned pair for this visit only.
  const [issued, setIssued] = useState<DeletionReceipt[]>([]);
  const [result, setResult] = useState<DeletionReceipt>();
  const [error, setError] = useState("");
  const form = useRef<HTMLFormElement>(null);

  function select(id: string, number: string) {
    setSession(id);
    setReceipt(number);
    setResult(undefined);
    setError("");
  }

  async function loadList() {
    setListError("");
    try {
      const rows = await listSessions();
      setItems(rows);
      setResult(previous => {
        if (!previous) return;
        const match = rows.find(row => row.sessionId === previous.sessionId && row.receipt === previous.receipt);
        return match ? { ...previous, erased: match.erased } : previous;
      });
    } catch (err) { setItems(undefined); setListError(problem(err)); }
  }
  async function refresh() {
    setBusy(true);
    try {
      await loadList();
      if (result) await lookup(result.sessionId, result.receipt);
    } finally { setBusy(false); }
  }
  useEffect(() => { void refresh(); }, []);

  async function change(item: SessionSummary, forget: boolean, key: string) {
    if (busy || !confirm(forget ? "刪除此工作階段和所有已儲存的問答？" : "清空問答並停止舊任務使用這段記憶？")) return;
    setBusy(true);
    select(item.sessionId, "");
    try {
      const data = await invalidate(item, forget, key);
      setReceipt(data.receipt);
      setIssued(rows => [data, ...rows]);
      setResult(data);
      if (location.hash.startsWith("#runs/")) location.hash = "runs";
      await loadList();
    } catch (err) { setError(problem(err)); }
    finally { setBusy(false); form.current?.scrollIntoView({ block: "nearest" }); }
  }

  async function check(id: string, number: string) {
    if (busy || !uuid.test(id) || !uuid.test(number)) return;
    setBusy(true);
    form.current?.scrollIntoView({ block: "nearest" });
    try { await lookup(id, number); }
    finally { setBusy(false); }
  }

  async function lookup(id: string, number: string) {
    select(id, number);
    try {
      const data = await readDeletion(id, number);
      const known = issued.find(row => row.sessionId === id && row.receipt === number);
      if (known && known.generation !== data.generation) throw new Failure(502);
      setResult(data);
      setItems(rows => rows?.map(row => row.sessionId === id && row.receipt === number ?
        { ...row, erased: data.erased } : row));
    } catch (err) { setError(problem(err)); }
  }

  const valid = uuid.test(session.trim()) && uuid.test(receipt.trim());
  return <section class="card privacy" aria-label="記憶與隱私">
    <fieldset disabled={busy}>
      <div class="row"><LockKeyhole/><h2>記憶與隱私</h2>
        <button class="push" aria-label="更新清理進度" onClick={refresh}><RefreshCw/></button>
      </div>
      <p>重設或刪除後，請保存兩個 ID。離開此頁後仍可用它們查詢個別收據。</p>
      <form ref={form} aria-label="清理收據" autoComplete="off" onSubmit={e => {
        e.preventDefault();
        void check(session.trim().toLowerCase(), receipt.trim().toLowerCase());
      }}>
        <div class="receipt-query">
          <label>工作階段 ID<input spellcheck={false} value={session} placeholder="工作階段 UUID"
            onInput={e => select(e.currentTarget.value, receipt)}/></label>
          <label>收據 ID<input spellcheck={false} value={receipt} placeholder="收據 UUID"
            onInput={e => select(session, e.currentTarget.value)}/></label>
          <button class="primary" disabled={!valid}><Search/>查詢收據</button>
        </div>
        {((session && !uuid.test(session.trim())) || (receipt && !uuid.test(receipt.trim()))) &&
          <p role="alert">請輸入完整的 UUID。</p>}
        {busy && <p role="status">更新中…</p>}
        {error && <p class="warning" role="alert">{error}</p>}
        {result && <p role="status" class="receipt-result">
          第 {result.generation - 1} 代記憶 · {result.erased ? "已清除" : "等待清理"}
        </p>}
      </form>
      {issued.length > 0 && <details>
        <summary>本頁收到的收據（{issued.length}）</summary>
        {issued.map(row => <button key={row.receipt} onClick={() => check(row.sessionId, row.receipt)}>
          第 {row.generation - 1} 代 · {row.receipt}
        </button>)}
      </details>}
      <p>最近 100 個沙盒工作階段。閒置 24 小時或建立滿 7 天後失效。沙盒備份到期政策尚未核准。</p>
      {listError && <p role="alert">{listError}</p>}
      {items?.length === 0 && <p>目前沒有工作階段。</p>}
      {items?.map(item => <Session key={item.sessionId + "/" + item.generation} item={item} change={change} check={check}/>)}
    </fieldset>
  </section>;
}
