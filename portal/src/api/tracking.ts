import { listTasks, readTask, cancelTask, type Session, type Status } from "@irminsul/sdk/portal";

export function active(status: Status) {
  return !["completed", "failed", "canceled", "denied"].includes(status);
}

const passive = (poll: boolean) => poll ? { "X-Portal-Poll": "1" as const } : {};
const delay = (response?: Response) => Number(response?.headers.get("Retry-After")) || 0;

export async function history(status: Status | undefined, cursor: string | undefined, signal: AbortSignal, poll: boolean) {
  const { response, data } = await listTasks({ query: { status, cursor }, signal, headers: passive(poll) });
  if (!data || !Array.isArray(data.tasks)) throw response?.status;
  return { data, after: delay(response), repeat: data.tasks.some(task => active(task.status)) };
}

export async function read(reference: string, signal: AbortSignal, poll: boolean) {
  if (!/^[A-Za-z0-9_-]{1,128}$/.test(reference)) throw 404;
  const { response, data } = await readTask({ path: { ref: reference }, signal, headers: passive(poll) });
  if (!data || data.ref !== reference) throw response?.status;
  return { data, after: delay(response), repeat: active(data.status) };
}

export async function cancel(session: Session, reference: string, key: string) {
  const { response, data } = await cancelTask({
    path: { ref: reference }, signal: AbortSignal.timeout(25000),
    headers: { "X-CSRF-Token": session.csrfToken, "Idempotency-Key": key },
  });
  if (response?.status !== 202 || data?.ref !== reference) throw response?.status;
}
