import { render } from "preact";
import { useEffect, useState } from "preact/hooks";
import { ArrowRight, LogOut, Network, UserRound } from "lucide-preact";
import { RetryButton } from "@irminsul/ui";
import { access, signOut, type Access } from "./api/session";
import { messages as t } from "./locales/zh-Hant";
import "./portal.css";

function App() {
  const [view, setView] = useState<Access>({ state: "loading" });
  async function refresh() {
    setView({ state: "loading" });
    try {
      setView(await access());
    } catch {
      setView({ state: "unavailable" });
    }
  }
  useEffect(() => { void refresh(); }, []);

  async function leave() {
    if (view.state !== "account") return;
    setView({ state: "loading" });
    try {
      await signOut(view.session);
      await refresh();
    } catch {
      setView({ state: "logoutFailed" });
    }
  }

  return <main>
    <div class="identity">
      <div class="brand"><Network aria-hidden="true"/>{t.brand}<span>{t.product}</span></div>
      <svg class="tree" aria-hidden="true" viewBox="0 0 320 300" fill="none">
        <circle cx="160" cy="140" r="128" stroke-dasharray="2 7"/>
        <circle cx="160" cy="140" r="100"/>
        <path d="M24 268h272M160 268V52m0 170-87-87V96m87 126 87-87V96M160 152l-45-45V60m45 92 45-45V60M120 182H55m145 0h65M84 268l76-46 76 46"/>
        {[[160,52],[73,96],[247,96],[115,60],[205,60],[55,182],[265,182],[160,222],[160,152]]
          .map(([x, y]) => <circle key={x + "-" + y} class="point" cx={x} cy={y} r="6"/>)}
      </svg>
    </div>
    <section aria-live="polite" aria-atomic="true">
      <UserRound class="avatar" aria-hidden="true"/>
      {view.state === "account" ? <>
        <p>{t.account}</p>
        <h1>{view.session.workspace}</h1>
        <p>{view.session.displayName}</p>
        <button type="button" onClick={leave}><LogOut aria-hidden="true"/>{t.signOut}</button>
      </> : <>
        <h1>{t[view.state][0]}</h1>
        <p>{t[view.state][1]}</p>
        {view.state === "login" ? view.providers.map(({ name, href }) =>
          <a key={href} href={href}>{t.signIn(name)}<ArrowRight aria-hidden="true"/></a>
        ) : view.state !== "loading" && <RetryButton label={t.retry} retry={refresh}/>}
      </>}
    </section>
  </main>;
}

render(<App/>, document.getElementById("portal")!);
