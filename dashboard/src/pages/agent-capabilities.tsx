import { useRef } from "preact/hooks";
import { Plus, Tags, X } from "lucide-preact";

export const slug = /^[a-z][a-z0-9-]{0,62}$/;
export const sampleCapability = "summarize-pull-request";
const limit = 64;

type Props = {
  names: string[];
  input: string;
  setInput: (value: string) => void;
  change: (names: string[]) => void;
};

export function AgentCapabilities({ names, input, setInput, change }: Props) {
  const field = useRef<HTMLInputElement>(null);
  const full = names.length >= limit;
  const error = !input ? "" : !slug.test(input) ? "請用小寫英文字母開頭，只能包含小寫字母、數字與連字號，最多 63 個字元。" :
    names.includes(input) ? "這個名稱已加入公開能力。" : "";

  function add() {
    if (!input || error || full) return;
    // These ASCII names use the same order as the frozen definition.
    change([...names, input].sort());
    setInput("");
    field.current?.focus();
  }

  return <section class="card capabilities" aria-label="公開能力">
    <div class="row">
      <Tags/><h2>公開能力</h2>
      <small class="push" role="status">{names.length} / {limit} 項</small>
    </div>
    <p>審核發布後，這些名稱會顯示在 Agent Card。新增名稱不會綁定私有 Skill 或授予工具權限。</p>
    <form class="row" onSubmit={e => { e.preventDefault(); add(); }}>
      <input ref={field} aria-label="公開能力名稱" aria-describedby="capability-help"
        aria-invalid={!!error} placeholder="例如 review-code" autoCapitalize="none"
        spellcheck={false} disabled={full} value={input} onInput={e => setInput(e.currentTarget.value)}/>
      <button disabled={full || !input || !!error}><Plus/>新增</button>
    </form>
    <div id="capability-help" class="hint" role={error ? "alert" : undefined}>
      {error || (full ? "已達 64 項上限，請先移除一項。" : input ?
        "請按 Enter 或「新增」加入清單，或清空輸入欄再儲存。" : "名稱最多 63 個字元，按 Enter 即可新增。")}
    </div>
    {names.length > 0 ? <ul>
      {names.map(name => <li key={name}>
        <span>{name}</span>
        <button aria-label={"移除公開能力 " + name} onClick={() => change(names.filter(item => item !== name))}><X/></button>
      </li>)}
    </ul> : <p>尚未設定公開能力。</p>}
    {(names.length !== 1 || names[0] !== sampleCapability) &&
      <p class="hint">此清單可儲存及凍結。目前沙盒發布範例只接受單一能力 {sampleCapability}。</p>}
  </section>;
}
