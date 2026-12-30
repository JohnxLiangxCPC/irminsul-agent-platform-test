import { useEffect, useLayoutEffect, useRef, useState } from "preact/hooks";
import { BadgeCheck, CircleCheck, CircleAlert, Plus, RotateCw, Send, TextCursorInput } from "lucide-preact";
import type { Agent, Session } from "@irminsul/sdk/portal";
import { submit, type Attempt } from "../api/tasks";
import { messages as t } from "../locales/zh-Hant";
import "./composer.css";

type Entry =
  | { phase: "sending" | "uncertain" | "limited"; request: Attempt }
  | { phase: "refused" | "invalid" | "blocked" | "conflict" }
  | { phase: "accepted"; ref: string };

// The directory stays mounted across navigation. An in-flight or uncertain
// request retains its original key and text there until session teardown.
export function useSubmissions(session: Session, expired: () => void) {
  const [entries, setEntries] = useState(new Map<string, Entry>());
  const active = useRef(new Set<string>());
  function update(id: string, entry?: Entry) {
    setEntries(old => {
      const next = new Map(old);
      if (entry) next.set(id, entry);
      else next.delete(id);
      return next;
    });
  }
  async function send(agentId: string, input: string) {
    if (active.current.has(agentId)) return;
    const prior = entries.get(agentId);
    if (prior && prior.phase !== "uncertain" && prior.phase !== "limited") return;
    const request = prior?.request ?? { agentId, input, key: crypto.randomUUID() };
    active.current.add(agentId);
    update(agentId, { phase: "sending", request });
    try {
      const result = await submit(session, request);
      if (result === "expired") return expired();
      if (typeof result === "object") update(agentId, { phase: "accepted", ref: result.ref });
      else if (result === "limited" || result === "uncertain") update(agentId, { phase: result, request });
      else update(agentId, { phase: result });
    } finally {
      active.current.delete(agentId);
    }
  }
  return { entries, send, reset: (id: string) => update(id) };
}

type Props = {
  agent?: Agent;
  allowed: boolean;
  open?: (reference: string) => void;
  submissions: ReturnType<typeof useSubmissions>;
};

export function Composer({ agent, allowed, submissions, open }: Props) {
  const [draft, edit] = useState("");
  const area = useRef<HTMLTextAreaElement>(null);
  const composing = useRef(false);
  const receipt = useRef<HTMLHeadingElement>(null);
  const awaiting = useRef(false);
  const entry = agent && submissions.entries.get(agent.id);
  useLayoutEffect(() => {
    if (!awaiting.current || entry?.phase !== "accepted") return;
    awaiting.current = false;
    // Do not move focus if the user has already moved on to another control.
    if (document.activeElement === document.body) receipt.current?.focus();
  }, [entry]);
  useEffect(() => {
    function resize() {
      if (area.current && document.activeElement === area.current) {
        area.current.scrollIntoView({ block: "nearest" });
      }
    }
    window.addEventListener("resize", resize);
    return () => window.removeEventListener("resize", resize);
  }, []);
  if (!agent?.acceptsText) return null;
  if (!allowed) return <p class="browse-only">{t.browseOnly}</p>;
  const again = () => {
    edit("");
    submissions.reset(agent.id);
    requestAnimationFrame(() => area.current?.focus());
  };
  if (entry?.phase === "accepted") return <section class="composer receipt" role="status">
    <CircleCheck aria-hidden="true"/><h2 ref={receipt} tabIndex={-1}>{t.accepted}</h2><p>{t.acceptedHint}</p>
    <details><summary>{t.reference}</summary><code>{entry.ref}</code></details>
    {open && <button onClick={() => open(entry.ref)}>{t.viewTask}</button>}
    <button onClick={again}><Plus/>{t.another}</button>
  </section>;
  const input = entry && "request" in entry ? entry.request.input : draft;
  const bytes = new TextEncoder().encode(input).length;
  const retry = entry?.phase === "uncertain" || entry?.phase === "limited";
  const busy = entry?.phase === "sending";
  const disabled = !input.trim() || bytes > 4096 || (!!entry && !retry);
  const send = () => {
    if (disabled || composing.current || !navigator.onLine) return;
    awaiting.current = true;
    void submissions.send(agent.id, input);
  };
  return <section class="composer">
    <div class="compose-title">
      <h2>{t.composer}</h2>
      {entry?.phase !== "refused" && <span><BadgeCheck aria-hidden="true"/>{t.permission}</span>}
    </div>
    <div class="compose-label">
      <label for="request">{t.prompt}</label>
      {!input && !entry && <button onClick={() => { edit(t.sample); area.current?.focus(); }}>
        <TextCursorInput aria-hidden="true"/>{t.suggestion}
      </button>}
    </div>
    <textarea id="request" ref={area} value={input} rows={6} placeholder={t.placeholder}
      aria-invalid={bytes > 4096} aria-describedby="limit keys" readOnly={!!entry && entry.phase !== "invalid"}
      onInput={e => { if (entry?.phase === "invalid") submissions.reset(agent.id); edit(e.currentTarget.value); }}
      onCompositionStart={() => { composing.current = true; }}
      onCompositionEnd={() => { composing.current = false; }}
      onBlur={() => { composing.current = false; }}
      onKeyDown={e => {
        // Some input methods report Enter with isComposing already cleared.
        if (composing.current || e.isComposing || e.keyCode === 229) return;
        if (e.key === "Enter" && (e.ctrlKey || e.metaKey) && !e.repeat && !entry) {
          e.preventDefault();
          send();
        }
      }}/>
    <div id="limit" class="count">{t.bytes(bytes)}</div>
    <div role="status">
      {bytes > 4096 ? <p class="warning">{t.tooLarge}</p> :
        busy ? <span class="announce">{t.sending}</span> :
        entry && <p class="warning"><CircleAlert aria-hidden="true"/>{t[entry.phase]}</p>}
    </div>
    <div class="submit-row">
      <small id="keys">{t.shortcut}</small>
      <button class="submit" disabled={disabled} onClick={send}>
        {retry || busy ? <RotateCw aria-hidden="true"/> : <Send aria-hidden="true"/>}
        {busy ? t.sending : retry ? t.retrySend : t.send}
      </button>
    </div>
  </section>;
}
