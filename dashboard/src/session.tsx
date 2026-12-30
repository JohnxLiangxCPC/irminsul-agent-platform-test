import type { ComponentChildren } from "preact";
import { useEffect, useState } from "preact/hooks";
import { loginPath } from "@irminsul/auth";
import { RetryButton } from "@irminsul/ui";
import { studioSession, logoutStudio } from "./api/studio";

type View = "loading" | "account" | "failed" | "logoutFailed" | { href: string; name: string }[];

export function Session({ children }: { children: (logout: () => void) => ComponentChildren }) {
  const [view, setView] = useState<View>("loading");
  async function check() {
    setView("loading");
    try {
      const { response, data, error } = await studioSession();
      if (response?.status === 200 && data?.csrfToken && typeof data.csrfToken === "string") {
        return setView("account");
      }
      if (response?.status === 401 && Array.isArray(error?.providers) && error.providers.length) {
        return setView(error.providers.map(({ id, name }) => ({ href: loginPath(id), name })));
      }
    } catch { /* No valid session response. */ }
    setView("failed");
  }
  useEffect(() => { void check(); }, []);

  async function leave() {
    setView("loading");
    try {
      await logoutStudio();
      location.replace("/");
    } catch {
      setView("logoutFailed");
    }
  }
  if (view === "account") return <>{children(leave)}</>;
  return <main class="card signin" aria-live="polite">
    <h1>Irminsul Studio</h1>
    {view === "loading" ? <p>正在確認登入狀態…</p> : Array.isArray(view) ?
      view.map(({ href, name }) => <a key={href} class="button primary" href={href}>使用 {name} 登入</a>) :
      <><p>{view === "logoutFailed" ? "無法確認登出" : "無法確認登入狀態"}</p>
        <RetryButton retry={check} label="重新檢查"/></>}
  </main>;
}
