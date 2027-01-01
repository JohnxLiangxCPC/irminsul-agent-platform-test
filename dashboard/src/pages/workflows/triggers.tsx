import { useRef, useState } from "preact/hooks";
import { RefreshCw } from "lucide-preact";
import * as sdk from "@irminsul/sdk/studio";
import { Failure } from "../../api/studio";
import { Select } from "./controls";
import type { Scalar } from "./model";

type Config = sdk.CreateWorkflowTriggerData["body"];
const policies = { skip: "略過", latest: "只補最近一次" };
const states = {
  pending: "待檢查",
  submitted: "已送出",
  denied: "未通過檢查",
  queued: "等待受理",
  working: "執行中",
  succeeded: "已完成",
  failed: "失敗",
  review_required: "需人工檢視",
  cancelled: "已取消",
  rejected: "已拒絕",
  timed_out: "已逾時",
};

export function Triggers({
  id,
  revision,
  canCreate,
  lock,
  input,
  follow,
  deny,
  busy,
}: {
  id: string;
  revision: number;
  canCreate: boolean;
  lock: (busy: boolean) => void;
  input: Record<string, Scalar>;
  follow: (task: string) => void;
  deny: () => void;
  busy: boolean;
}) {
  const [time, setTime] = useState("08:30");
  const [zone, setZone] = useState(Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC");
  const [missed, setMissed] = useState<keyof typeof policies>("skip");
  const [rows, setRows] = useState<sdk.WorkflowTrigger[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const operation = useRef({ stamp: "", key: "" });
  async function update(change?: Config | string) {
    if (loading || (typeof change === "object" && !canCreate)) return;
    if (typeof change === "string" && !confirm("永久停用 v" + revision + " 的觸發條件？已受理的任務仍會繼續執行。\n" + change)) return;
    lock(true);
    setLoading(true);
    setError("");
    const request = { throwOnError: true, path: { id } } as const;
    try {
      if (typeof change === "string") {
        await sdk.disableWorkflowTrigger({ ...request, path: { id, trigger: change } });
      } else if (change) {
        const stamp = JSON.stringify(change);
        if (operation.current.stamp !== stamp) operation.current = { stamp, key: crypto.randomUUID() };
        await sdk.createWorkflowTrigger({
          ...request,
          headers: { "Idempotency-Key": operation.current.key },
          body: change,
        });
      }
      setRows((await sdk.listWorkflowTriggers(request)).data);
      if (change && typeof change !== "string") operation.current.stamp = "";
    } catch (e) {
      const status = e instanceof Failure ? e.status : 0;
      if (status === 401) deny();
      if ([401, 403, 404].includes(status)) setRows([]);
      setError(
        status === 400
          ? "請確認時間和 IANA 時區名稱。"
          : status === 422
            ? "請檢查測試輸入是否符合版本要求。"
            : status === 403
              ? "需要流程觸發權限才能建立。"
              : "無法更新觸發條件，請重新整理並確認權限。",
      );
    } finally {
      setLoading(false);
      lock(false);
    }
  }
  return (
    <details
      class="wf-triggers"
      onToggle={(e) => {
        if (e.currentTarget.open) void update();
      }}
    >
      <summary>排程與 Webhook</summary>
      <p>觸發時使用這個私有版本與一般情境。須另行啟動對應服務。</p>
      <fieldset disabled={loading || busy}>
        {canCreate ? (
          <>
            <div class="wf-inline">
              <label>
                每日時間
                <input type="time" value={time} onInput={(e) => setTime(e.currentTarget.value)} />
              </label>
              <label>
                時區
                <input value={zone} placeholder="Asia/Taipei" onInput={(e) => setZone(e.currentTarget.value)} />
              </label>
            </div>
            <Select
              label="錯過排程時"
              value={missed}
              options={Object.entries(policies)}
              set={(v) => setMissed(v as keyof typeof policies)}
            />
            <p>排程會儲存上方測試輸入。Webhook 由已驗證的發送端提供輸入。</p>
            <div class="wf-choices">
              <button
                disabled={!time || !zone.trim()}
                onClick={() => update({ kind: "daily", time, zone: zone.trim(), missed, input })}
              >
                建立排程
              </button>
              <button onClick={() => update({ kind: "webhook" })}>建立 Webhook</button>
            </div>
          </>
        ) : <p>可查看或停用這個版本的觸發條件。建立時請切回已註冊的最新草稿。</p>}
        <div class="wf-inline">
          <h3>觸發條件 · {rows.length}</h3>
          <button aria-label="重新整理觸發條件" onClick={() => update()}>
            <RefreshCw />
          </button>
        </div>
        {error && <p role="alert">{error}</p>}
        {rows.map((t) => (
          <article key={t.id}>
            <strong>{t.kind === "daily" ? "每日 " + t.time + " · " + t.zone : "Webhook"}</strong>
            <small>
              {t.kind === "daily" && t.missed ? "錯過時" + policies[t.missed] + " · " : ""}
              {t.enabled ? "已啟用" : "已停用"}
            </small>
            {t.enabled && t.due && <small>下次執行（本機）{new Date(t.due).toLocaleString()}</small>}
            {t.kind === "webhook" && <code>/hooks/v1/workflows/{t.id}</code>}
            {t.state && <small>最近一次 · {states[t.state]}</small>}
            <div class="wf-choices">
              {t.task && <button onClick={() => t.task && follow(t.task)}>查看任務</button>}
              {t.enabled && (
                <button onClick={() => update(t.id)}>{t.kind === "daily" ? "停用排程" : "停用 Webhook"}</button>
              )}
            </div>
          </article>
        ))}
      </fieldset>
    </details>
  );
}
