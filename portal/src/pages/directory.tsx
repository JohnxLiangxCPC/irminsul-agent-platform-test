import { useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import type { Agent, ListAgentsResponse, Session } from "@irminsul/sdk/portal";
import { ClipboardList, ArrowLeft, ChevronLeft, ChevronRight, LayoutGrid, LogOut, Menu, Network,
  RefreshCw, Search, SearchX, ShieldAlert, Star, X, Folder } from "lucide-preact";
import { RetryButton } from "@irminsul/ui";
import { changeFavorite, directory } from "../api/directory";
import { History, TaskDetail } from "./history";
import { Composer, useSubmissions } from "../components/composer";
import { AgentCard } from "../components/agent";
import { messages as t } from "../locales/zh-Hant";
import "./directory.css";

type Props = { session: Session; leave: () => void; expired: () => void };
type Result = "loading" | "offline" | "denied" | "unavailable" | "missing" | ListAgentsResponse;
const initial = () => ({ path: location.pathname, search: "", pages: [] as string[] });

export function Directory({ session, leave, expired }: Props) {
  const [view, setView] = useState(initial);
  const submissions = useSubmissions(session, expired);
  const [menu, setMenu] = useState(false);
  const [pending, setPending] = useState(false);
  const [result, setResult] = useState<Result>("loading");
  const [revision, refresh] = useState(0);
  const [notice, announce] = useState("");
  const sequence = useRef(0);
  const input = useRef<HTMLInputElement>(null);
  const toggle = useRef<HTMLButtonElement>(null);
  const content = useRef<HTMLDivElement>(null);
  const navigating = useRef(false);
  const favorite = view.path === "/favorites";
  const id = /^\/agents\/([A-Za-z0-9_][\w.-]{0,127})$/.exec(view.path)?.[1];
  const tracking = session.capabilities.includes("history");
  const tasks = view.path === "/tasks" || view.path.startsWith("/tasks/");
  const reference = view.path.slice("/tasks/".length);
  const title = favorite ? t.favorites : t.directory;
  const reset = () => {
    navigating.current = true;
    sequence.current++;
    setResult("loading");
    announce("");
    setMenu(false);
    setView(initial());
  };
  function go(path: string) {
    history.pushState(null, "", path);
    reset();
  }
  useEffect(() => {
    window.addEventListener("popstate", reset);
    return () => window.removeEventListener("popstate", reset);
  }, []);

  // Move focus once per navigation. Passive refreshes must not interrupt
  // typing or return keyboard users to the start of the navigation rail.
  useLayoutEffect(() => {
    if (!navigating.current) return;
    navigating.current = false;
    const target = content.current?.querySelector<HTMLElement>(".back, h1");
    if (!target) return;
    if (target.tagName === "H1") target.tabIndex = -1;
    target.focus({ preventScroll: true });
    window.scrollTo(0, 0);
  }, [view]);

  function failure(code: unknown) {
    announce("");
    if (code === 401) return expired();
    setResult(code === 403 ? "denied" : code === 404 ? "missing" : "unavailable");
  }

  useEffect(() => {
    if (tasks) return;
    if (!session.capabilities.includes("discover")) {
      setResult("denied");
      return;
    }
    let controller: AbortController | undefined;
    const load = async (poll: boolean) => {
      controller?.abort();
      const request = ++sequence.current;
      if (document.hidden) {
        setResult("loading");
        announce("");
        return;
      }
      if (!navigator.onLine) {
        setResult("offline");
        announce("");
        return;
      }
      controller = new AbortController();
      try {
        const data = await directory(session, { id, favorites: favorite, q: view.search.trim() || undefined,
          cursor: view.pages.at(-1) }, controller.signal, poll);
        if (request === sequence.current) setResult(data);
      } catch (code) {
        if (request === sequence.current) failure(code);
      }
    };
    const revalidate = () => void load(true);
    const timer = window.setTimeout(() => void load(false), view.search ? 220 : 0);
    const poll = window.setInterval(revalidate, 15000);
    document.addEventListener("visibilitychange", revalidate);
    const events = ["focus", "online", "offline"];
    events.forEach(name => window.addEventListener(name, revalidate));
    return () => {
      sequence.current++;
      controller?.abort();
      clearTimeout(timer);
      clearInterval(poll);
      document.removeEventListener("visibilitychange", revalidate);
      events.forEach(name => window.removeEventListener(name, revalidate));
    };
  }, [view, revision]);

  function update(search: string, pages: string[] = []) {
    sequence.current++;
    setResult("loading");
    announce("");
    setView({ ...view, search, pages });
  }

  async function change(agent: Agent) {
    if (pending) return;
    setPending(true);
    const request = ++sequence.current;
    try {
      await changeFavorite(session, agent);
      if (request === sequence.current) announce(agent.favorite ? t.removed : t.saved);
      refresh(n => n + 1);
    } catch (code) {
      if (request === sequence.current) failure(code);
    } finally {
      setPending(false);
    }
  }

  const data = typeof result !== "string" ? result : undefined;
  const empty = typeof result === "string" ? result : result.agents.length ? undefined :
    id ? "missing" : view.search.trim() ? "miss" : favorite ? "emptyFavorites" : "empty";
  const retry = () => { if (tasks) refresh(n => n + 1); else update(view.search); };
  const items = [["/", LayoutGrid, t.directory], ["/favorites", Star, t.favorites], ["/tasks", ClipboardList, t.myTasks]] as const;
  return <div class="shell" onKeyDown={event => {
    if (menu && event.key === "Escape" && !event.isComposing) {
      setMenu(false);
      toggle.current?.focus();
    }
  }}>
    <aside class={menu ? "open" : ""}>
      <div class="brand"><Network aria-hidden="true"/>{t.brand}<span>{t.product}</span></div>
      <button ref={toggle} class="toggle" aria-expanded={menu} aria-controls="sections" aria-label={t.menu}
        onClick={() => setMenu(!menu)}>{menu ? <X/> : <Menu/>}</button>
      <nav id="sections" aria-label={t.navigation}>
        {items.filter(([path]) => path !== "/tasks" || tracking).map(([path, Icon, label]) => <a key={path} href={path}
          aria-current={(path === view.path || (id && path === "/") || (tasks && path === "/tasks")) ? "page" : undefined}
          onClick={event => {
            if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) return;
            event.preventDefault();
            go(path);
          }}><Icon aria-hidden="true"/>{label}</a>)}
      </nav>
      <div class="person">
        <span aria-hidden="true">{Array.from(session.displayName)[0]}</span>
        <strong>{session.displayName}</strong>
        <button aria-label={t.signOut} title={t.signOut} onClick={leave}><LogOut/></button>
      </div>
    </aside>
    <main class="workspace">
      <header class="project">
        <Folder aria-hidden="true"/><span>{t.account}</span><strong>{session.workspace}</strong>
        <button onClick={retry} disabled={pending}><RefreshCw aria-hidden="true"/>{t.reload}</button>
      </header>
      <div class="content" ref={content}>
        {tasks ? !tracking ? <p role="alert">{t.noHistory}</p> :
          reference ? <TaskDetail key={reference} reference={reference} go={go} expired={expired}
            revision={revision} session={session} start={agent => {
              if (submissions.entries.get(agent)?.phase === "accepted") submissions.reset(agent);
              go("/agents/" + agent);
            }}/> :
          <History session={session} go={go} expired={expired} revision={revision}/> : <>
        {id ? <button class="back" onClick={() => go("/")}><ArrowLeft/>{t.back}</button> : <>
          <h1>{title}</h1>
          <p class="hint">{favorite ? t.favoriteHint : t.directoryHint}</p>
          <div class="search">
            <Search aria-hidden="true"/>
            <input ref={input} aria-label={t.search} placeholder={t.search} maxLength={256}
              value={view.search} onInput={e => update(e.currentTarget.value)}/>
            {view.search && <button aria-label={t.clear} onClick={() => { update(""); input.current?.focus(); }}><X/></button>}
          </div>
        </>}
        <div role="status" class="feedback">
          {empty ? <div class="empty">
            {empty === "denied" ? <ShieldAlert/> : empty === "loading" ? <RefreshCw/> : <SearchX/>}
            <h2>{t[empty === "denied" ? "noAccess" : empty][0]}</h2>
            <p>{t[empty === "denied" ? "noAccess" : empty][1]}</p>
            {empty === "unavailable" && <RetryButton label={t.retry} retry={retry}/>}
            {(empty === "emptyFavorites" || (empty === "missing" && !id)) &&
              <button onClick={() => go("/")}>{t.back}</button>}
          </div> : notice && <span>{notice}</span>}
        </div>
        {id && <div class="selected">
          {data?.agents[0] && <AgentCard agent={data.agents[0]} busy={pending} change={change}/>}
          <Composer key={id} agent={data?.agents[0]} allowed={session.capabilities.includes("submit")}
            submissions={submissions} open={tracking ? ref => go("/tasks/" + ref) : undefined}/>
        </div>}
        {data && !id && <>
          <div class="agent-grid">
            {data.agents.map(agent => <AgentCard key={agent.id} agent={agent} busy={pending}
              change={change} open={() => go("/agents/" + agent.id)}/>)}
          </div>
          {(view.pages.length > 0 || data.nextCursor) && <div class="paging">
            <button disabled={!view.pages.length} onClick={() => update(view.search, view.pages.slice(0, -1))}>
              <ChevronLeft/>{t.previous}</button>
            <span>{t.page(view.pages.length + 1)}</span>
            <button disabled={!data.nextCursor} onClick={() => update(view.search, [...view.pages, data.nextCursor!])}>
              {t.next}<ChevronRight/></button>
          </div>}
        </>}
        {tracking && !favorite && <History recent session={session} go={go} expired={expired} revision={revision}
          key={[...submissions.entries.values()].map(v => v.phase === "accepted" ? v.ref : "").join()}/>}
        </>}
      </div>
    </main>
  </div>;
}
