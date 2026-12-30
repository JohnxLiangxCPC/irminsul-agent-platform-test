import { useEffect, useRef, useState } from "preact/hooks";
import { ArrowLeft, ChevronLeft, ChevronRight, CircleCheck, CircleX, Clock3, Copy, History as Past,
  Plus, RefreshCw, Square, ArrowRight } from "lucide-preact";
import type { Session, Status } from "@irminsul/sdk/portal";
import { active, cancel, history, read } from "../api/tracking";
import { Answer } from "../components/answer";
import { messages as t } from "../locales/zh-Hant";
import "./history.css";

type Props = { session: Session; go: (path: string) => void; expired: () => void; revision: number };
type Report<T> = { data: T; after: number; repeat: boolean };
type Issue = "loading" | "recovering" | "taskOffline" | "readDenied";

function usePoll<T>(key: string, expired: () => void, request: (s: AbortSignal, passive: boolean) => Promise<Report<T>>) {
  const [state, set] = useState<{ key?: string; data?: T; issue?: Issue }>({ issue: "loading" });
  const [attempt, reset] = useState(0);
  useEffect(() => {
    let timer: number | undefined;
    let controller: AbortController | undefined;
    let delay = 2000;
    function schedule(minimum = 0) {
      const jitter = Math.min(15000, delay * (1 + Math.random() * .15));
      timer = window.setTimeout(resume, Math.min(2147483647, Math.max(jitter, minimum * 1000)));
      delay = Math.min(15000, delay * 1.7);
    }
    function stop() {
      clearTimeout(timer);
      controller?.abort();
    }
    async function check(passive: boolean) {
      stop();
      if (document.hidden) return set({ issue: "loading" });
      if (!navigator.onLine) return set({ issue: "taskOffline" });
      controller = new AbortController();
      const { signal } = controller;
      try {
        const result = await request(AbortSignal.any([signal, AbortSignal.timeout(35000)]), passive);
        if (signal.aborted) return;
        set({ key, data: result.data });
        if (result.repeat) schedule(result.after);
      } catch (code) {
        if (signal.aborted) return;
        if (code === 401) return expired();
        if (code === 403 || code === 404) return set({ issue: "readDenied" });
        set({ issue: "recovering" });
        schedule();
      }
    }
    const resume = () => void check(true);
    const changes = ["focus", "online", "offline"];
    changes.forEach(name => window.addEventListener(name, resume));
    document.addEventListener("visibilitychange", resume);
    set({ issue: "loading" });
    void check(false);
    return () => {
      stop();
      changes.forEach(name => window.removeEventListener(name, resume));
      document.removeEventListener("visibilitychange", resume);
    };
  }, [key, attempt]);
  // A page or filter change renders before its effect can abort the old read.
  const current = state.key === key;
  return { data: current ? state.data : undefined, issue: state.issue ?? (current ? undefined : "loading" as const),
    retry: () => reset(n => n + 1) };
}

function State({ issue, retry }: { issue: Issue; retry: () => void }) {
  return <div class="task-state" role="status">
    <p>{issue === "loading" ? t.loading[0] : t[issue]}</p>
    {issue !== "loading" && issue !== "taskOffline" && <button onClick={retry}><RefreshCw/>{t.retry}</button>}
  </div>;
}

const format = new Intl.DateTimeFormat("zh-TW", { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false });
function when(value: string) {
  return <time dateTime={value}>{format.format(new Date(value))}</time>;
}
function Badge({ status }: { status: Status }) {
  const Icon = status === "completed" ? CircleCheck : active(status) ? Clock3 : CircleX;
  return <span class={"status " + status}><Icon aria-hidden="true"/>{t.statuses[status]}</span>;
}

export function History({ session, go, expired, revision, recent = false }: Props & { recent?: boolean }) {
  const [status, filter] = useState<Status>();
  const [pages, change] = useState<string[]>([]);
  const cursor = pages.at(-1);
  const { data, issue, retry } = usePoll(JSON.stringify([status, cursor, revision]), expired,
    (signal, passive) => history(session, status, cursor, signal, passive));
  return <section class={recent ? "history recent" : "history"}>
    <header>
      {recent ? <h2><Past aria-hidden="true"/>{t.recent}</h2> : <div><h1>{t.myTasks}</h1><p>{t.taskHint}</p></div>}
      {recent ? <button onClick={() => go("/tasks")}>{t.allTasks}<ArrowRight/></button> :
        <select aria-label={t.filter} value={status ?? ""} onChange={e => {
          filter((e.currentTarget.value || undefined) as Status | undefined);
          change([]);
        }}>
          <option value="">{t.allStates}</option>
          {Object.entries(t.statuses).map(([code, label]) => <option key={code} value={code}>{label}</option>)}
        </select>}
    </header>
    {issue && <State issue={issue} retry={() => cursor ? change([]) : retry()}/>}
    {data && <>
      {!data.tasks.length && <p class="task-state" role="status">{t.historyEmpty}</p>}
      {!!data.tasks.length && <div class="task-list">
        {data.tasks.slice(0, recent ? 3 : undefined).map(item =>
          <button key={item.ref} onClick={() => go("/tasks/" + item.ref)}>
            <strong>{item.agentName ?? item.agentId}</strong>{when(item.submittedAt)}
            <Badge status={item.status}/><ChevronRight aria-hidden="true"/>
          </button>)}
      </div>}
      {!recent && (pages.length > 0 || data.nextCursor) && <div class="paging">
        <button disabled={!pages.length} onClick={() => change(pages.slice(0, -1))}><ChevronLeft/>{t.previous}</button>
        <span>{t.page(pages.length + 1)}</span>
        <button disabled={!data.nextCursor} onClick={() => change([...pages, data.nextCursor!])}>{t.next}<ChevronRight/></button>
      </div>}
    </>}
  </section>;
}

type Detail = Props & { reference: string; start: (agent: string) => void };
export function TaskDetail({ reference, session, go, expired, revision, start }: Detail) {
  const { data, issue, retry } = usePoll(reference + ":" + revision, expired, (signal, passive) => read(session, reference, signal, passive));
  const [sending, busy] = useState(false);
  const [notice, announce] = useState("");
  const [copy, label] = useState(t.copy as string);
  const key = useRef("");
  const locked = useRef(false);
  async function request() {
    if (locked.current || !data?.canCancel) return;
    locked.current = true;
    busy(true);
    key.current ||= crypto.randomUUID();
    try {
      await cancel(session, reference, key.current);
      announce(t.awaitingCancel);
    } catch (code) {
      if (code === 401) return expired();
      announce(code === 403 || code === 404 ? t.cancelDenied : t.cancelUnclear);
    } finally {
      busy(false);
      locked.current = false;
      retry();
    }
  }
  async function copyId() {
    try { await navigator.clipboard.writeText(reference); label(t.copied); }
    catch { label(t.manualCopy); }
  }
  return <section class="task-detail">
    <button class="back" onClick={() => go("/tasks")}><ArrowLeft/>{t.backHistory}</button>
    {issue && <State issue={issue} retry={retry}/>}
    {data && <>
      <header>
        <div><h1>{data.agentName ?? data.agentId}</h1><p>{t.submitted} · {when(data.submittedAt)}</p></div>
        <div role="status" aria-live="polite" aria-atomic="true"><Badge status={data.status}/></div>
      </header>
      <div class="task-columns">
        <article>
          <h2>{t.answer}</h2>
          {data.status === "completed" && data.answer ? <Answer text={data.answer}/> :
            <p>{data.status === "completed" ? t.noAnswer : data.status === "unknown" ? t.unconfirmed :
              data.status === "cancel_requested" ? t.awaitingCancel :
              active(data.status) ? t.awaitResult : t.statuses[data.status]}</p>}
          {data.costPending && <p class="cost">{t.costPending}</p>}
          {active(data.status) && notice && data.status !== "cancel_requested" && <p role="status">{notice}</p>}
          <div class="actions">
            {data.canCancel && session.capabilities.includes("cancel") &&
              <button disabled={sending} onClick={request}><Square/>{sending ? t.requesting : t.cancel}</button>}
            {!active(data.status) && <button onClick={() => start(data.agentId)}><Plus/>{t.another}</button>}
          </div>
        </article>
        <section>
          <h2>{t.activity}</h2>
          <ol>{data.activity?.map(({ status, at }, i) =>
            <li key={i}>{i === 0 ? t.submitted : t.statuses[status]}{when(at)}</li>)}</ol>
          <details>
            <summary>{t.reference}</summary><code>{reference}</code>
            <button onClick={copyId}><Copy aria-hidden="true"/>{copy}</button>
          </details>
        </section>
      </div>
    </>}
  </section>;
}
