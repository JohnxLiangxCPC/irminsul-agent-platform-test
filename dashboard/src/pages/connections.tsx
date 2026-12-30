import { ArrowRight, Cable, Check, CircleHelp, Cpu, PlugZap, RefreshCw, ShieldAlert, Wrench } from "lucide-preact";
import type { Catalog } from "../api/studio";

const states = {
  compatible: [Check, "相容"],
  blocked: [ShieldAlert, "已阻擋"],
  unverified: [CircleHelp, "未驗證"],
} as const;

export function Connections({ catalog, refresh }: { catalog: Catalog; refresh: () => void }) {
  const { report, models, tools } = catalog;
  const rows = [
    [Cpu, "模型目錄", models.length + " 個可用模型", report.models],
    [Wrench, "MCP 工具", tools.length + " 個唯讀工具", report.readTools],
    [PlugZap, "模型工具呼叫", "依模型別名驗證", report.toolCalling],
    [Cable, "正式環境連線", "僅測試模擬閘道", "unverified"],
  ] as const;
  const ready = report.toolCalling === "compatible" && report.readTools === "compatible" &&
    models.some(m => m.toolCalling) && tools.length > 0;
  return <>
    <header>
      <div><h1>Connections</h1><p>檢查專案權限與 Celestia 閘道的相容性。</p></div>
      <button onClick={refresh}><RefreshCw/>重新檢查</button>
    </header>
    <section class="card">
      <div class="row"><div class="tile"><Cable/></div>
        <div><h2>Celestia Sandbox</h2><p>{report.tenant} / {report.project} · {report.revision}</p></div>
        <a class="button primary push" href="#builder">開啟 Builder<ArrowRight/></a>
      </div>
      <dl>
        <div><dt>連線 ID</dt><dd>{report.connectionId}</dd></div>
        <div><dt>驗證身分</dt><dd>{report.actor}</dd></div>
        <div><dt>上次檢查</dt><dd>{new Date(report.testedAt * 1000).toLocaleString("zh-TW", {hour12:false})}</dd></div>
      </dl>
      {!ready && <p class="warning" role="alert">目前的連線缺少 PR 摘要所需的模型或唯讀工具。</p>}
      {rows.map(([Icon, title, description, status]) => {
        const [Badge, text] = states[status];
        return <div key={title} class="row capability">
          <Icon/><div><strong>{title}</strong><p>{description}</p></div>
          <span class={"badge push " + status}><Badge/>{text}</span>
        </div>;
      })}
    </section>
  </>;
}
