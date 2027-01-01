import { render } from "preact";
import { useEffect, useState } from "preact/hooks";
import { BookOpen, Bot, Cable, ChevronRight, FlaskConical, Folder, History, Layers3, LoaderCircle, ShieldAlert } from "lucide-preact";
import { Session } from "./session";
import { RetryButton } from "@irminsul/ui";
import { discover, Failure, type Catalog } from "./api/studio";
import { AgentHistory } from "./pages/agent-history";
import { Builder } from "./pages/builder";
import { Connections } from "./pages/connections";
import { Playground } from "./pages/playground";
import { WorkflowRelease } from "./pages/workflow-release";
import { PrivateCandidate } from "./pages/private-candidate";
import { Releases } from "./pages/releases";
import { Skills } from "./pages/skills";
import { Runs } from "./pages/runs";
import { Workflow } from "lucide-preact";
import { Workflows } from "./pages/workflows";
import "./studio.css";
import "./activity.css";

type Status = "loading" | "denied" | "incompatible" | "empty" | "offline";
const messages = {
  loading: ["正在檢查連線", "讀取專案權限與目錄…"],
  denied: ["沒有存取權限", "請確認登入狀態與專案的編輯權限。"],
  incompatible: ["連線不相容", "需要支援工具呼叫的模型與已驗證的唯讀工具。"],
  empty: ["沒有可用資源", "請確認專案已設定沙盒並授權模型與工具。"],
  offline: ["無法連線", "暫時無法讀取專案，請稍後重試。"],
};

function Notice({ status, retry }: { status: Status; retry: () => void }) {
  const [title, body] = messages[status];
  return <section class="card notice" role="status">
    {status === "loading" ? <LoaderCircle class="spin"/> : <ShieldAlert/>}
    <h2>{title}</h2><p>{body}</p>
    {status !== "loading" && <RetryButton retry={retry} label="重新檢查"/>}
  </section>;
}

const pages = {
  builder: [Bot, "Agent Builder"],
  connections: [Cable, "Connections"],
  playground: [FlaskConical, "Playground"],
  releases: [Layers3, "Releases"],
  runs: [History, "Runs"],
  skills: [BookOpen, "Skills"],
  workflows: [Workflow, "Workflows"],
} as const;

function currentPage(): { page: keyof typeof pages; id?: string; task?: string; template?: string } {
  const [name, id, task] = location.hash.slice(1).split("/");
  const page = Object.hasOwn(pages, name) ? name as keyof typeof pages : "builder";
  return { page, id, task };
}

function App({ logout }: { logout: () => void }) {
  const [{ page, id, task, template }, setPage] = useState(currentPage);
  function startWorkflow(name: string, source: string) {
    history.pushState(null, "", "#workflows/" + name);
    setPage({ page: "workflows", id: name, template: source });
  }
  const [catalog, setCatalog] = useState<Catalog>();
  const [status, setStatus] = useState<Status>();
  const refresh = async () => {
    setStatus("loading");
    try {
      const next = await discover();
      setCatalog(next);
      setStatus(undefined);
    } catch (err) {
      const code = err instanceof Failure ? err.status : 0;
      if (code === 401 || code === 403 || code === 404) setCatalog(undefined);
      setStatus(code === 401 || code === 403 ? "denied" : code === 404 ? "empty" :
        code === 502 ? "incompatible" : "offline");
    }
  };
  useEffect(() => {
    const navigate = () => setPage(currentPage());
    window.addEventListener("hashchange", navigate);
    return () => window.removeEventListener("hashchange", navigate);
  }, []);
  // Publisher-only identities can open Releases without author catalog grants.
  const releases = page === "releases";
  const skills = page === "skills";
  const requiresCatalog = !releases && !skills && page !== "workflows";
  useEffect(() => {
    if (requiresCatalog && !catalog) void refresh();
  }, [requiresCatalog]);
  const info = catalog?.report;
  const builder = page === "builder";
  const unavailable = catalog && (!catalog.models.length || !catalog.tools.length ? "empty" :
    !catalog.models.some(m => m.toolCalling) || info?.toolCalling !== "compatible" ||
    info.readTools !== "compatible" || info.models !== "compatible" ? "incompatible" : undefined);
  return <>
    <aside>
      <div class="brand">
        <svg viewBox="0 0 36 38" aria-hidden="true">
          <path d="M18 0 27 9 18 18 9 9ZM1 10 15 24V35L1 21ZM35 10 21 24V35L35 21Z"/>
        </svg>
        Irminsul <small>Studio</small>
      </div>
      <nav aria-label="工作區">
        {Object.entries(pages).map(([key, [Icon, label]]) =>
          <a key={key} href={"#" + key} aria-label={label} aria-current={page === key ? "page" : undefined}>
            <Icon/><span>{key === "builder" ? <><span class="agent-prefix">Agent </span>Builder</> : label}</span>
          </a>
        )}
      </nav>
      {info && <div class="account">
        <span>{info.actor[0].toUpperCase()}</span>
        <div><strong>{info.actor}</strong><p>{info.tenant} / {info.project}</p></div>
      </div>}
    </aside>
    <main>
      <div class="bar"><Folder/>{info?.project ?? "Studio"}<ChevronRight/>
        <strong>{pages[page][1]}</strong>
        <span class="badge push"><i/>Sandbox · 模擬環境</span>
        <button type="button" class="logout" onClick={logout}>登出</button>
      </div>
      <div class="workspace">
        {releases && (id === "workflow" ? <WorkflowRelease/> :
          id === "private" ? <PrivateCandidate key={task} initial={task}/> : <Releases/>)}
        {skills && <Skills/>}
        {page === "workflows" && (
          <Workflows key={id} id={id} task={task} template={template} start={startWorkflow} />
        )}
        {builder && status !== "loading" && (status || unavailable) && <header>
          <h1>Agent Builder</h1>
          <AgentHistory id={new URL(location.href).searchParams.get("draft") ?? undefined}/>
        </header>}
        {requiresCatalog && status && <Notice status={status} retry={refresh}/>}
        {!status && catalog && page === "playground" && <Playground id={id} task={task}/>}
        {!status && catalog && page === "runs" && <Runs id={id} key={[info?.connectionId, info?.actor].join("/")} sessions={catalog.report.sessions}/>}
        {!status && catalog && page === "connections" && <Connections catalog={catalog} refresh={refresh}/>}
        {!status && builder && unavailable && <Notice status={unavailable} retry={refresh}/>}
        {catalog && !unavailable && <div hidden={!builder || !!status}>
          <Builder key={[info?.connectionId, info?.actor].join("/")} catalog={catalog}/>
        </div>}
      </div>
    </main>
  </>;
}

render(<Session>{logout => <App logout={logout}/>}</Session>, document.getElementById("studio")!);
