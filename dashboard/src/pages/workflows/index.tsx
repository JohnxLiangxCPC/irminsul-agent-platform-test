import { useEffect, useRef, useState } from "preact/hooks";
import { CheckCheck, FileDiff, FlaskConical, GitFork, RefreshCw, Save, ShieldCheck } from "lucide-preact";
import * as sdk from "@irminsul/sdk/studio";
import { Failure } from "../../api/studio";
import { Compare, Trial } from "./activity";
import { Canvas } from "./canvas";
import { Inspector } from "./inspector";
import { connect, diagnostics, layers, loopOf, problem, starter, validId, type Change } from "./model";
import "./workflow.css";

const request = { throwOnError: true } as const;
const pages = [
  ["流程設計", GitFork],
  ["私有測試", FlaskConical],
  ["版本比較", FileDiff],
] as const;
const templates: Record<string, string> = {
  "revise-guide": "指南修訂迴圈",
  "pr-risk": "PR 風險分流",
  "nested-guide": "指南雙層迴圈",
  "guide-parent": "委派指南修訂",
  "parallel-pr": "PR 平行審查",
  "pr-specialist": "PR 專家審查",
  "ai-guide": "AI 指南審查",
  "approval-guide": "指南人工核准",
};
function initial(doc: sdk.Workflow) {
  const nodes = doc.spec.nodes;
  if (nodes.delegate) return "delegate";
  return nodes.route ? "route" : nodes.check ? "check" : nodes.gather ? "gather" : "start";
}

export function Workflows({ id, task, template, start }: {
  id?: string;
  task?: string;
  template?: string;
  start: (name: string, source: string) => void;
}) {
  const name = id && validId(id) ? id : "revise-guide",
    path = { name };
  const [page, setPage] = useState(task ? 1 : 0),
    [other, setOther] = useState(""),
    [source, setSource] = useState(""),
    [notice, setNotice] = useState("");
  const [rows, setRows] = useState<sdk.WorkflowRevision[]>([]),
    [doc, setDoc] = useState(() => starter(name, template));
  const [selected, select] = useState(() => initial(doc)),
    [wire, setWire] = useState<number>();
  const [busy, setBusy] = useState(!template),
    [error, setError] = useState(""),
    [valid, setValid] = useState("");
  const [retry, refresh] = useState(0),
    [blocked, setBlocked] = useState(false);
  const saveKey = useRef(crypto.randomUUID());
  const head = rows[0],
    graph = doc.spec;
  const issue = problem(graph),
    dirty = !head || doc !== head.document;
  const registered = !dirty && head?.state === "registered";
  const etag = { "If-Match": '"' + (head?.revision ?? 0) + '"' };
  const state = dirty
    ? "尚未儲存"
    : registered
      ? "已註冊"
      : head?.state === "pending"
        ? "註冊中"
        : head?.state === "refused"
          ? "註冊遭拒"
          : "已儲存";

  function canLeave() {
    return !dirty || (!head && !template && JSON.stringify(doc) === JSON.stringify(starter(name))) ||
      confirm("切換流程會捨棄尚未儲存的修改。繼續嗎？");
  }
  function open(target: string) {
    if (!busy && validId(target) && target !== name && canLeave()) location.hash = "workflows/" + target;
  }
  function launch() {
    if (busy || !validId(other) || other === name) return;
    if (!source) return open(other);
    if (blocked || !Object.hasOwn(templates, source)) return;
    setNotice("");
    const origin = location.hash;
    void perform(async () => {
      const { data } = await sdk.readWorkflow({ ...request, path: { name: other } });
      if (location.hash !== origin) return;
      if (data.length) {
        setNotice("這個識別碼已有流程。請更換識別碼，或選擇開啟原流程。");
        return;
      }
      if (canLeave()) start(other, source);
    });
  }
  function deny() {
    setRows([]);
    const local = starter(name);
    setDoc(local);
    select(initial(local));
    setPage(0);
    setValid("");
    setWire(undefined);
    setBlocked(true);
    setError("需要專案作者與 sandbox 連線授權。目前只能在本機編輯範例。");
  }
  function fail(e: unknown) {
    const code = e instanceof Failure ? e.status : 0;
    if (code === 401 || code === 403) return deny();
    setError(
      code === 412
        ? "版本已變更。請重新載入最新草稿。"
        : code === 422
          ? "流程無法儲存，請重新驗證。"
          : code === 409
            ? "操作衝突，請重新載入確認版本。"
            : "無法完成操作，請檢查連線後重試。",
    );
  }
  async function read() {
    const { data } = await sdk.readWorkflow({ ...request, path });
    const saved = data[0]?.document;
    setRows(data);
    setBlocked(false);
    if (!saved) {
      const local = starter(name, template);
      setDoc(local);
      select((current) => (Object.hasOwn(local.spec.nodes, current) ? current : initial(local)));
      setValid("");
      saveKey.current = crypto.randomUUID();
    } else {
      setDoc(saved);
      select((current) => (Object.hasOwn(saved.spec.nodes, current) ? current : saved.spec.entry));
      setValid(data[0].digest);
    }
    setWire(undefined);
  }
  async function perform(fn: () => Promise<void>) {
    setBusy(true);
    setError("");
    try {
      await fn();
    } catch (e) {
      fail(e);
    } finally {
      setBusy(false);
    }
  }
  useEffect(() => {
    if (task) setPage(1);
  }, [task]);
  useEffect(() => {
    // A template starts after an empty scoped lookup. The first save still requires If-Match "0".
    if (!template) void perform(read);
  }, []);
  useEffect(() => {
    if (!head || head.state !== "pending" || dirty || busy) return;
    let active = true,
      timer: number;
    async function poll(count: number) {
      if (count >= 30) {
        setError("尚未收到註冊確認。請確認已啟動 workflow-runtime，再重新整理。");
        return;
      }
      timer = window.setTimeout(async () => {
        try {
          const { data } = await sdk.readWorkflow({ ...request, path });
          if (!active) return;
          if (data[0]?.revision !== head.revision) return fail(new Failure(412));
          if (data[0].state === "pending") void poll(count + 1);
          else {
            setRows(data);
            setDoc(data[0].document);
            setError("");
          }
        } catch (e) {
          if (active) fail(e);
        }
      }, 450);
    }
    void poll(0);
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [head, dirty, busy, retry]);

  const change: Change = (apply, node) => {
    if (busy) return;
    const copy = structuredClone(doc);
    apply(copy.spec, copy.spec.nodes[selected]!);
    setDoc(copy);
    setWire(undefined);
    setValid("");
    saveKey.current = crypto.randomUUID();
    if (!blocked) setError("");
    if (node) select(node);
  };
  function pick(k: string) {
    if (wire === undefined) {
      select(k);
      return;
    }
    const order = layers(graph).flat();
    if (
      !loopOf(graph, selected) ||
      loopOf(graph, selected) !== loopOf(graph, k) ||
      order.indexOf(k) >= order.indexOf(selected)
    ) {
      setError("請選擇同一迴圈內較早的節點。");
      return;
    }
    change((g) => connect(g, selected, wire, "return/" + k));
  }
  async function check() {
    const { data } = await sdk.checkWorkflow({ ...request, body: doc });
    if (data.valid && data.digest) setValid(data.digest);
    else setError(diagnostics[data.reason ?? ""] ?? "未通過驗證，請檢查流程設定。");
  }
  async function save() {
    const { data } = await sdk.saveWorkflow({
      ...request,
      path,
      body: doc,
      headers: { ...etag, "Idempotency-Key": saveKey.current },
    });
    if (data.digest !== valid) throw new Failure(409);
    await read();
  }
  async function freeze() {
    if (dirty || !head || !confirm("凍結 v" + head.revision + " 並註冊為私有測試版本？\n" + head.digest))
      return;
    await sdk.registerWorkflow({ ...request, path, headers: etag });
    await read();
  }
  const props = { graph, id: selected, change };
  return (
    <div class="wf">
      <header>
        <div>
          <h1>工作流程</h1>
          <p>編排節點、設定返回條件，再以私有版本驗證。</p>
        </div>
        <div class="wf-choices">
          <select
            aria-label="切換流程"
            disabled={busy}
            value={name}
            onChange={(e) => {
              const v = e.currentTarget.value;
              e.currentTarget.value = name;
              open(v);
            }}
          >
            {Object.entries(templates).map(([key, text]) => (
              <option value={key} key={key}>
                {text}
              </option>
            ))}
            {!Object.hasOwn(templates, name) && <option value={name}>{name}</option>}
          </select>
          <details class="wf-open">
            <summary>新建或開啟</summary>
            <form class="card" onSubmit={e => { e.preventDefault(); launch(); }}>
              <fieldset disabled={busy}>
                <label>
                  流程識別碼
                  <input placeholder="my-flow" value={other} autoComplete="off" onInput={e => {
                    setOther(e.currentTarget.value);
                    setNotice("");
                  }} />
                </label>
                {other && !validId(other) && <p>請用小寫字母開頭，限 64 個英數字、底線或連字號，避開保留名稱。</p>}
                {other === name && <p>這是目前的流程，請使用其他識別碼。</p>}
                <label>
                  起始範本
                  <select aria-label="起始範本" value={source} onChange={e => {
                    setSource(e.currentTarget.value);
                    setNotice("");
                  }}>
                    <option value="">開啟原流程或新建空白流程</option>
                    {Object.entries(templates).map(([key, text]) => (
                      <option value={key} key={key}>{text}</option>
                    ))}
                  </select>
                </label>
                {source && <p>使用內建範本建立未儲存的草稿。測試前須另行驗證、儲存與註冊。</p>}
                {source === "guide-parent" && <p>需指定自己已註冊的子工作流版本。</p>}
                {source && blocked && <p>請先確認作者與連線授權。</p>}
                {notice && <p role="alert">{notice}</p>}
                <button class="primary" disabled={!validId(other) || other === name || (!!source && blocked)}>
                  {source ? "從範本建立" : "開啟流程"}
                </button>
              </fieldset>
            </form>
          </details>
        </div>
      </header>
      <div class="wf-menu">
        {pages.map(([label, Icon], i) => (
          <button key={i} aria-pressed={i === page} onClick={() => setPage(i)}>
            <Icon />
            {label}
          </button>
        ))}
      </div>
      <div class="wf-actions">
        <div class="wf-inline">
          <strong>
            {name} {head && "· v" + head.revision}
          </strong>
          <span class="badge">{state}</span>
          {template && !head && !blocked && <small>範本 · {templates[template]}</small>}
          <button
            aria-label="重新載入草稿"
            title="重新載入草稿"
            disabled={busy}
            onClick={() => {
              if (!dirty || confirm("重新載入會捨棄未儲存的變更。繼續嗎？")) {
                refresh(retry + 1);
                void perform(read);
              }
            }}
          >
            <RefreshCw />
          </button>
        </div>
        {page === 0 && (
          <div class="wf-choices">
            <button disabled={busy || !!issue || blocked} onClick={() => perform(check)}>
              <ShieldCheck />
              {valid ? "驗證通過" : "驗證"}
            </button>
            <button disabled={busy || !dirty || !valid || blocked} onClick={() => perform(save)}>
              <Save />
              儲存
            </button>
            <button
              class="primary"
              disabled={busy || dirty || !!head?.candidate || blocked}
              onClick={() => perform(freeze)}
            >
              <CheckCheck />
              註冊私有版本
            </button>
          </div>
        )}
      </div>
      {(error || (page === 0 && issue)) && <p role="alert">{error || issue}</p>}
      {page === 0 && (
        <fieldset disabled={busy} aria-disabled={busy} class="wf-editor">
          <Canvas
            {...props}
            pick={pick}
            wire={wire}
            stop={() => {
              setWire(undefined);
              if (!blocked) setError("");
            }}
          />
          <Inspector pins={head?.skill_pins ?? []} key={selected} {...props} wire={setWire} />
        </fieldset>
      )}
      {page === 1 && !blocked && (
        <Trial
          key={(head?.revision ?? 0) + "/" + (task ?? "")}
          rows={rows}
          registered={registered}
          loading={busy}
          name={name}
          task={location.hash.split("/")[2]}
          deny={deny}
        />
      )}
      {page === 2 && <Compare rows={rows} />}
    </div>
  );
}
