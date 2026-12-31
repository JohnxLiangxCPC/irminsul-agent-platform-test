import { useEffect, useState } from "preact/hooks";
import { BookOpen, Check, Search, X } from "lucide-preact";
import type { AgentV11, SkillPin, SkillTool } from "@irminsul/sdk/studio";
import { bindingRelease, Failure, skillVersions, type SkillComparison, type SkillRelease } from "../api/studio";
import { Changes } from "./skill-review";

export type Choices = AgentV11["spec"]["skillBindings"];
type Verified = { release: SkillRelease, requirements: SkillTool[] };
type Preview = Verified & { comparison: SkillComparison, unavailable?: string };
const keyOf = (tool: SkillTool) => tool.namespace + "/" + tool.name;

function missing(entry: Verified, tools: SkillTool[]) {
  return entry.requirements.filter(t => !tools.some(tool => keyOf(tool) === keyOf(t))).map(keyOf);
}

// Refresh saved selections on opening a draft and after every change.
// The server independently resolves the same selectors on save and freeze.
export function useBindings(choices: Choices, tools: SkillTool[]) {
  const signature = JSON.stringify(choices);
  const [checked, setChecked] = useState<{ signature: string, entries: (Verified | null)[] }>();
  useEffect(() => {
    if (!choices.length) return;
    let current = true;
    async function verify() {
      const entries: (Verified | null)[] = [];
      for (const choice of choices) {
        try {
          const { release, comparison } = await bindingRelease(choice.name, choice.version);
          entries.push({ release, requirements: comparison.changes.toolsAdded });
        } catch { entries.push(null); }
        if (!current) return;
      }
      setChecked({ signature, entries });
    }
    void verify();
    return () => { current = false; };
  }, [signature]);
  const entries = checked?.signature === signature ? checked.entries : [];
  const waiting = entries.length !== choices.length;
  const issue = entries.some(e => !e) ? "有套件已撤銷或無法驗證，請重新選擇或移除。" :
    entries.some(e => e && missing(e, tools).length) ? "請先選取套件要求的唯讀工具，或移除該套件。" : "";
  return { entries, waiting, issue };
}

type Props = {
  choices: Choices, pins: SkillPin[], tools: SkillTool[], entries: (Verified | null)[],
  change: (choices: Choices) => void,
  workflow?: boolean,
};

export function AgentSkills({ choices, pins, tools, entries, change, workflow }: Props) {
  const [name, setName] = useState("");
  const [rows, setRows] = useState<SkillRelease[]>();
  const [before, setBefore] = useState<number>();
  const [preview, setPreview] = useState<Preview>();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  function reset() {
    setPreview(undefined);
    setRows(undefined);
    setBefore(undefined);
    setError("");
  }
  async function search(skill: string, cursor?: number) {
    setBusy(true);
    setName(skill);
    reset();
    try {
      const page = await skillVersions(skill, cursor);
      setRows(cursor && rows ? rows.concat(page) : page);
      setBefore(page.length === 50 ? page.at(-1)?.revision : undefined);
    } catch { setError("無法讀取可用版本，請確認名稱及存取權限。"); }
    finally { setBusy(false); }
  }
  async function inspect(row: SkillRelease) {
    setBusy(true);
    setPreview(undefined);
    setError("");
    try {
      const { release, comparison } = await bindingRelease(row.name, row.version);
      if (release.id !== row.id || release.digest !== row.digest) throw new Failure(409);
      const target = { release, requirements: comparison.changes.toolsAdded };
      const previous = pins.find(p => p.name === row.name) ?? choices.find(c => c.name === row.name);
      if (!previous || previous.version === row.version) {
        setPreview({ ...target, comparison });
        return;
      }
      try {
        const diff = await bindingRelease(row.name, row.version, previous.version);
        if (diff.release.id !== row.id || diff.release.digest !== row.digest ||
            ("digest" in previous && diff.comparison.base?.digest !== previous.digest)) throw new Failure(409);
        setPreview({ ...target, comparison: diff.comparison });
      } catch (err) {
        if (!(err instanceof Failure) || err.status !== 404) throw err;
        // A withdrawn baseline must never be fetched from staging or cached files.
        const fresh = await bindingRelease(row.name, row.version);
        if (fresh.release.id !== row.id || fresh.release.digest !== row.digest) throw new Failure(409);
        setPreview({ ...target, comparison: fresh.comparison, unavailable: previous.version });
      }
    } catch { reset(); setError("這個版本已失效或無法比較，請重新查詢。"); }
    finally { setBusy(false); }
  }
  const keep = (skill: string) => choices.filter(c => c.name !== skill);
  const selected = preview && choices.find(c => c.name === preview.release.name);
  const required = preview ? missing(preview, tools) : [];
  function apply() {
    if (!preview || required.length) return;
    const { name, version } = preview.release;
    change(workflow ? [{ name, version }] : [...keep(name), { name, version }].sort((a, b) => a.name < b.name ? -1 : 1));
    reset();
    setName("");
  }
  return <section class="card agent-skills" aria-label="私有 Skill 綁定">
    <div class="row"><BookOpen/><h2>私有 Skill 綁定</h2><small class="push">已綁定 {choices.length} 項</small></div>
    <p>{workflow ? "每個節點可選一個已核准版本。變更後需重新註冊流程。" : "依名稱查詢已核准的版本。更新時需重新凍結 Agent。"}</p>
    <fieldset disabled={busy} aria-busy={busy}>
      {choices.map((c, i) => {
        const entry = entries[i];
        return <div class="review-entry" key={c.name}>
          <div class="row skill-review-status">
            <strong>{c.name} · {c.version}</strong>
            <button class="push" onClick={() => search(c.name)}>變更版本</button>
            <button aria-label={"移除 " + c.name} onClick={() => { reset(); change(keep(c.name)); }}><X/></button>
          </div>
          {entry ? <><small><code>{entry.release.digest}</code></small>
            {missing(entry, tools).map(key => <p key={key}>缺少工具　{key}</p>)}</> :
            <p>{entry === null ? "無法驗證此版本" : "正在查驗版本…"}</p>}
        </div>;
      })}
      <form class="skill-open" onSubmit={e => { e.preventDefault(); void search(name.trim()); }}>
        <input aria-label="查詢 Skill 名稱" value={name} placeholder="code-review" maxLength={63}
          onInput={e => { reset(); setName(e.currentTarget.value); }}/>
        <button disabled={!name.trim()}><Search/>查詢版本</button>
      </form>
      {error && <p role="alert" class="warning">{error}</p>}
      {rows && !rows.length && <p>查無可綁定的版本。</p>}
      <div class="skill-log">{rows?.map(row => <button key={row.id} class="skill-history release-row"
        aria-current={preview?.release.id === row.id ? "true" : undefined} onClick={() => inspect(row)}>
        <strong>{row.version}</strong><small>檢視變更</small><span>{row.changeSummary}</span>
      </button>)}
      {before && <button onClick={() => search(name, before)}>載入更早的版本</button>}</div>
      {preview && <div class="binding-preview">
        {preview.unavailable && <p class="warning">原版本 {preview.unavailable} 已無法取得。請確認新版本的全部內容。</p>}
        <Changes view={preview.comparison}/>
        {required.length > 0 && <p class="warning">{workflow ? "請先在輸入對應選擇唯讀結果" : "請先在 MCP 工具中選取"}　{required.join("、")}</p>}
        <button class="primary skill-save" onClick={apply}
          disabled={!!required.length || selected?.version === preview.release.version || (!selected && choices.length >= 64)}>
          <Check/>{selected?.version === preview.release.version ? "已綁定此版本" : selected ? "確認變更版本" : "綁定此版本"}
        </button>
      </div>}
    </fieldset>
  </section>;
}
