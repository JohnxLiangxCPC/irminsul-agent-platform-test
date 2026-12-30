import { useEffect, useRef, useState } from "preact/hooks";
import { LockKeyhole, RefreshCw, RotateCcw, Trash2 } from "lucide-preact";
import type { SessionSummary } from "@irminsul/sdk/studio";
import { invalidate, listSessions } from "../api/studio";
import { problem } from "./run";

function Session({ item, refresh }: { item: SessionSummary; refresh: () => Promise<void> }) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const keys = useRef({ reset: crypto.randomUUID(), forget: crypto.randomUUID() });
  async function change(forget: boolean) {
    if (busy || !confirm(forget ? "刪除此工作階段和所有已儲存的問答？" : "清空問答並停止舊任務使用這段記憶？")) return;
    setBusy(true);
    setError("");
    try {
      await invalidate(item, forget, forget ? keys.current.forget : keys.current.reset);
      if (location.hash.startsWith("#runs/")) location.hash = "runs";
      else await refresh();
    } catch (err) { setError(problem(err)); }
    finally { setBusy(false); }
  }
  return <article class="memory">
    <strong>工作階段 {item.sessionId.slice(0, 8)} · 第 {item.generation} 代</strong>
    <p>版本 {item.versionId.slice(0, 8)} · {item.active ? "有效至 " + new Date(item.expiresAt * 1000).toLocaleString() : "已停用"}</p>
    {item.receipt && <p role="status">收據 {item.receipt.slice(0, 8)} · {item.erased ? "已清除" : "等待清理"}</p>}
    {item.active && <div class="row">
      <button disabled={busy} onClick={() => change(false)}><RotateCcw/>重設記憶</button>
      <button disabled={busy} onClick={() => change(true)}><Trash2/>刪除工作階段</button>
    </div>}
    {error && <p role="alert">{error}</p>}
  </article>;
}

export function Privacy() {
  const [items, setItems] = useState<SessionSummary[]>();
  const [error, setError] = useState("");
  async function refresh() {
    setError("");
    try { setItems(await listSessions()); }
    catch (err) { setItems(undefined); setError(problem(err)); }
  }
  useEffect(() => { void refresh(); }, []);
  return <section class="card">
    <div class="row"><LockKeyhole/><h2>記憶與隱私</h2>
      <button class="push" aria-label="更新清理進度" onClick={refresh}><RefreshCw/></button>
    </div>
    <p>最近 100 個沙盒工作階段。閒置 24 小時或建立滿 7 天後失效。沙盒備份到期政策尚未核准。</p>
    {error && <p role="alert">{error}</p>}
    {items?.length === 0 && <p>目前沒有工作階段。</p>}
    {items?.map(item => <Session key={item.sessionId + "/" + item.generation} item={item} refresh={refresh}/>)}
  </section>;
}
