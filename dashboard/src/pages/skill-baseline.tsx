import type { SkillComparison, SkillRevision } from "../api/studio";

export function Baseline<T extends SkillRevision>({ view, rows, registry, more, choose }: {
  view: SkillComparison, rows: T[], registry?: boolean, more: boolean, choose: (base?: T) => void,
}) {
  const { target, base } = view;
  const choices = rows.filter(row => registry ? row.revision !== target.revision : row.revision < target.revision);
  const previous = choices.find(row => row.revision < target.revision);
  if (!choices.length) return null;
  const label = registry ? "登錄比較基準" : "草稿比較基準";
  return <div class="skill-baseline">
    <div class="row">
      <label>{label}
        <select aria-label={label} value={base?.revision ?? ""} onChange={e => {
          const revision = Number(e.currentTarget.value);
          choose(choices.find(row => row.revision === revision));
        }}>
          <option value="">完整檔案（不比較）</option>
          {choices.map(row => <option key={row.revision} value={row.revision}>#{row.revision} · {row.version}</option>)}
        </select>
      </label>
      {(base || previous) && <button onClick={() => choose(base ? undefined : previous)}>
        {base ? "顯示全部內容" : registry ? "與前一登錄版本比較" : "與前一修訂比較"}
      </button>}
    </div>
    {more && <small>可從{registry ? "版本" : "修訂"}紀錄載入更早的比較基準。</small>}
  </div>;
}
