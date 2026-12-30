import { Activity, Check, CircleAlert } from "lucide-preact";
import type { ReleaseReview } from "../api/studio";

type Report = NonNullable<ReleaseReview["manifest"]["evaluation"]>;
const scenarios = { success: "摘要成功", refusal: "拒絕合併", timeout: "讀取逾時", lostReply: "回應遺失" };
const results = {
  passed: "通過", tool_policy: "工具違規", output_shape: "輸出格式不符", cost: "成本超額",
  latency: "耗時超標", step_outcome: "執行結果不符",
};
const coverage = {
  complete: "完整", missing: "缺少評測", binding: "任務關聯不符", submission: "缺少送出紀錄",
  receipt: "缺少送出回執", admission: "受理紀錄不完整", claim: "缺少領取紀錄", intent: "呼叫意圖不完整",
  resolution: "執行結果不完整", terminal: "結案紀錄不完整", assessment: "評測紀錄不符",
  sequence: "執行順序不符", outbox: "缺少傳送紀錄",
};
const step = (n: number | null) => n === null ? "" : n === 0 ? "整次執行 · " : "步驟 " + n + " · ";

export function Evaluation({ report }: { report: Report }) {
  const cases = report.cases;
  const gaps = cases.filter(c => c.audit !== "complete").length;
  const passed = cases.filter(c => c.reason === "passed").length;
  const failed = cases.filter(c => c.reason && c.reason !== "passed").length;
  const ready = passed === cases.length && !gaps;
  return <section class="card release-diff evaluation" aria-label="PR 評測與稽核">
    <div class="row"><Activity/><h2>PR 評測與稽核</h2>
      <span class={"badge push " + (ready ? "compatible" : "draft")}>{passed} / {cases.length} 評測通過</span>
    </div>
    <p>{report.profile} · 每案上限 {report.maxUnits.toLocaleString("zh-TW")} 模擬單位。稽核涵蓋本機事件與傳送佇列。</p>
    {!ready && <div class="release-warning" role="alert"><CircleAlert/><div>
      {!!gaps && <div>{gaps} 案稽核不完整。請核對缺漏的紀錄，再重新整理。</div>}
      {!!failed && <div>{failed} 案未通過評測。請修正後建立新預覽並重測。</div>}
    </div></div>}
    <table aria-label="各情境評測結果">
      <thead><tr><th>測試情境</th><th>模擬單位</th><th>總耗時</th><th>評測結果</th><th>稽核紀錄</th></tr></thead>
      <tbody>{cases.map(c => {
        const ok = c.reason === "passed" && c.audit === "complete";
        return <tr key={c.scenario} class={ok ? "" : "retest"}>
          <th scope="row"><span class="row">{ok ? <Check/> : <CircleAlert/>}{scenarios[c.scenario]}</span></th>
          <td data-side="模擬單位">{c.units === null ? "—" : <>
            {c.units.toLocaleString("zh-TW")}
            <span class="budget" aria-hidden="true"><i style={{ width: Math.min(100, 100 * c.units / report.maxUnits) + "%" }}/></span>
          </>}</td>
          <td data-side="總耗時">{c.elapsedUs === null ? "—" : (c.elapsedUs / 1000).toFixed(1) + " ms"}</td>
          <td data-side="評測結果">{c.reason ? step(c.failedStep) + results[c.reason] : "未評測"}</td>
          <td data-side="稽核紀錄">{step(c.auditStep)}{coverage[c.audit]}</td>
        </tr>;
      })}</tbody>
    </table>
  </section>;
}
