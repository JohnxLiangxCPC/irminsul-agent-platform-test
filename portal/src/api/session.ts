import { loginPath, sessionConfig } from "@irminsul/auth";
import { logout, readSession, type Session } from "@irminsul/sdk/portal";
import { client } from "@irminsul/sdk/portal/client";

client.setConfig(sessionConfig());

export type Access =
  | { state: "login"; expired?: boolean; providers: { href: string; name: string }[] }
  | { state: "account"; session: Session }
  | { state: "loading" | "denied" | "unavailable" | "logoutFailed" };

function label(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

export async function access(): Promise<Access> {
  const { data, error, response } = await readSession();
  if (response?.status === 200 && data && label(data.subject) && label(data.displayName) &&
      label(data.workspace) && Array.isArray(data.capabilities) && label(data.csrfToken)) {
    return { state: "account", session: data };
  }
  if (response?.status === 403) return { state: "denied" };
  if (response?.status === 401 && error && typeof error === "object" && "providers" in error &&
      Array.isArray(error.providers) && error.providers.length) {
    const providers = error.providers.map(({ id, name }) => {
      if (!label(id) || !label(name)) throw new Error("Invalid provider");
      return { href: loginPath(id), name };
    });
    return { state: "login", providers };
  }
  return { state: "unavailable" };
}

// Bind each read to the session that rendered this tab. A different tab
// can replace the shared cookie while this page still has an open task.
export function readHeaders(session: Session, poll: boolean) {
  return { "X-CSRF-Token": session.csrfToken, ...(poll ? { "X-Portal-Poll": "1" as const } : {}) };
}

export async function signOut(session: Session) {
  const { response } = await logout({ headers: { "X-CSRF-Token": session.csrfToken } });
  if (response?.status !== 204) throw new Error("Logout failed");
}
