import { submitTask, type Session } from "@irminsul/sdk/portal";

export type Attempt = { key: string; agentId: string; input: string };
type Failure = "uncertain" | "limited" | "refused" | "conflict" | "invalid" | "blocked" | "expired";

export async function submit(session: Session, { key, agentId, input }: Attempt): Promise<Failure | { ref: string }> {
  try {
    const { data, response, error } = await submitTask({
      headers: { "Idempotency-Key": key, "X-CSRF-Token": session.csrfToken },
      body: { agentId, input }, signal: AbortSignal.timeout(25000),
    });
    switch (response?.status) {
      case 202:
        return data && typeof data.ref === "string" && /^[A-Za-z0-9_-]{1,128}$/.test(data.ref)
          ? { ref: data.ref } : "uncertain";
      case 400: return "invalid";
      case 401: return "expired";
      case 403: case 404: case 422: return "refused";
      case 409: return "conflict";
      case 429: return "limited";
      default: return error?.code === "binding_changed" ? "blocked" : "uncertain";
    }
  } catch {
    return "uncertain";
  }
}
