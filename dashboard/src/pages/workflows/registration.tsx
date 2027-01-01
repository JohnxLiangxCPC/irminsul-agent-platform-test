import { useState } from "preact/hooks";
import { readWorkflow, type WorkflowRevision } from "@irminsul/sdk/studio";
import { Failure, uuid } from "../../api/studio";

export function registeredVersion(row: WorkflowRevision, name: string) {
  return row.state === "registered" && !!row.candidate && uuid.test(row.candidate) &&
    row.document.metadata.name === name && Number.isSafeInteger(row.revision) && row.revision > 0 &&
    /^sha256:[0-9a-f]{64}$/.test(row.digest);
}

export function Registration({ name, rows, selected, disabled, choose, deny }: {
  name: string;
  rows: WorkflowRevision[];
  selected?: WorkflowRevision;
  disabled: boolean;
  choose: (row?: WorkflowRevision) => void;
  deny: () => void;
}) {
  const [number, setNumber] = useState("");
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);
  const valid = /^[1-9][0-9]*$/.test(number) && Number.isSafeInteger(Number(number));
  const recent = rows.filter(row => registeredVersion(row, name));
  async function load(revision: number) {
    if (disabled || loading) return;
    setError("");
    setLoading(true);
    choose();
    try {
      const { data } = await readWorkflow({ path: { name }, query: { revision }, throwOnError: true });
      const row = data[0];
      const known = rows.find(r => r.revision === revision);
      if (!row) throw new Failure(404);
      if (data.length !== 1 || row.revision !== revision || !registeredVersion(row, name) ||
          (known && (row.digest !== known.digest || (known.candidate && row.candidate !== known.candidate))) ||
          rows.some(r => r.revision !== revision && r.candidate === row.candidate))
        throw new Failure(409);
      setNumber("");
      choose(row);
    } catch (e) {
      const status = e instanceof Failure ? e.status : 0;
      if (status === 401 || status === 403) return deny();
      setError(status === 404 ? "找不到可存取的已註冊版本。" : "無法確認版本資料，請重新查詢。");
    } finally {
      setLoading(false);
    }
  }
  return (
    <section class="wf-registration" aria-label="私有測試版本">
      <h2>私有測試版本</h2>
      <fieldset disabled={disabled || loading} aria-busy={loading}>
        {!!recent.length && <div class="wf-choices">
          {recent.map(row => (
            <button key={row.candidate} aria-pressed={selected?.candidate === row.candidate}
              disabled={selected?.candidate === row.candidate} onClick={() => load(row.revision)}>
              選用 v{row.revision}
            </button>
          ))}
        </div>}
        <form class="wf-inline" onSubmit={e => { e.preventDefault(); if (valid) void load(Number(number)); }}>
          <label>
            修訂號
            <input inputMode="numeric" placeholder="輸入版本號碼" value={number} onInput={e => {
              setError("");
              setNumber(e.currentTarget.value);
              if (selected) choose();
            }} />
          </label>
          <button disabled={!valid}>載入版本</button>
        </form>
      </fieldset>
      {error && <p role="alert">{error}</p>}
      {selected ? <div class="wf-record">
        <strong>測試目標 · {name} v{selected.revision}</strong>
        <small>版本識別碼　{selected.candidate}</small>
        <small>內容摘要　{selected.digest}</small>
      </div> : !error && <p>{loading ? "正在查詢…" : "請先註冊流程，或選擇已註冊的版本。未儲存的修改不會送出。"}</p>}
    </section>
  );
}
