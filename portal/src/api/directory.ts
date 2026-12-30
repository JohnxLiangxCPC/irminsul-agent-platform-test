import { addFavorite, listAgents, removeFavorite, type Agent, type ListAgentsData,
  type Session } from "@irminsul/sdk/portal";
import { readHeaders } from "./session";

export async function directory(session: Session, query: ListAgentsData["query"], signal: AbortSignal, poll: boolean) {
  const { data, response } = await listAgents({ query, signal, headers: readHeaders(session, poll) });
  if (!data || !Array.isArray(data.agents)) throw response?.status;
  return data;
}

export async function changeFavorite(session: Session, agent: Agent) {
  const update = agent.favorite ? removeFavorite : addFavorite;
  const { response } = await update({
    path: { id: agent.id }, headers: { "X-CSRF-Token": session.csrfToken },
  });
  if (response?.status !== 204) throw response?.status;
}
