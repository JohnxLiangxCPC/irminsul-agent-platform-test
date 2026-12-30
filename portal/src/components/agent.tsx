import type { Agent } from "@irminsul/sdk/portal";
import { ArrowUpRight, BookOpen, ChartColumn, CodeXml, FileText, Languages,
  MessagesSquare, Star, Workflow, ScanText } from "lucide-preact";
import { messages as t } from "../locales/zh-Hant";

function symbol(id: string) {
  if (/review|code|^pr-/.test(id)) return [CodeXml, "violet"] as const;
  if (/translate|language/.test(id)) return [Languages, "orange"] as const;
  if (/report|data|analysis/.test(id)) return [ChartColumn, "teal"] as const;
  if (/search|document/.test(id)) return [ScanText, "blue"] as const;
  if (/meeting|chat/.test(id)) return [MessagesSquare, "rose"] as const;
  if (/guide|knowledge/.test(id)) return [BookOpen, "indigo"] as const;
  if (/workflow|ops/.test(id)) return [Workflow, "teal"] as const;
  return [FileText, "indigo"] as const;
}

type Props = {
  agent: Agent;
  busy: boolean;
  change: (agent: Agent) => void;
  open?: () => void;
};

export function AgentCard({ agent, busy, change, open }: Props) {
  const [Icon, tone] = symbol(agent.id);
  const action = agent.favorite ? t.remove : t.save;
  return <article class={open ? "agent" : "agent detail"}>
    <div class={"symbol " + tone}><Icon aria-hidden="true"/></div>
    <button type="button" class="pin" aria-label={action + " " + agent.name}
      title={action} aria-pressed={agent.favorite} disabled={busy} onClick={() => change(agent)}>
      <Star aria-hidden="true" fill={agent.favorite ? "currentColor" : "none"}/>
    </button>
    {open ? <h2><button type="button" onClick={open}>
      {agent.name}<ArrowUpRight aria-hidden="true"/>
    </button></h2> : <h1>{agent.name}</h1>}
    <p>{agent.description}</p>
    {!agent.acceptsText && <strong>{t.unsupported}</strong>}
    {!open && <dl>
      <dt>{t.input}</dt><dd>{agent.acceptsText ? t.text : t.unsupported}</dd>
      <dt>{t.memory}</dt><dd>{t.taskOnly}</dd>
    </dl>}
  </article>;
}
