import type { Agent, Tool, ReadVersionResponse } from "@irminsul/sdk/studio";

function fields(agent: Agent, tools: Tool[]) {
  const { model, instructions, limits, skills } = agent.spec;
  const pins = agent.spec.tools?.map(t => {
    const pin = tools.find(p => p.name === t.name && p.namespace === t.namespace);
    return [t.namespace + "/" + t.name, pin?.schemaDigest ?? "已無權限"].join(" · ");
  });
  return {
    "代理名稱": agent.metadata.name,
    "模型別名": model.alias,
    "指令": instructions,
    "唯讀工具": pins?.join("\n") || "無",
    "輸出上限": model.maxOutputTokens,
    "模型呼叫": limits?.maxModelCalls,
    "工具呼叫": limits?.maxToolCalls,
    "執行秒數": limits?.maxWallSeconds,
    "工具結果大小": limits?.maxToolResultBytes,
    "記憶範圍": agent.spec.memory?.mode === "session" ? "允許工作階段記憶" : "單次任務",
    "公開能力": skills?.join("、") || "無",
    "私有 Skill 綁定": agent.apiVersion === "irminsul.celestia.dev/v1.1" ?
      agent.spec.skillBindings.map(s => s.name + " · " + s.version).join("\n") : "無",
  };
}

export function compare(agent: Agent, tools: Tool[], version?: ReadVersionResponse) {
  const next = fields(agent, tools);
  const before = version && fields(version.content.agent, version.content.toolSchemas);
  return (Object.keys(next) as (keyof typeof next)[])
    .filter(key => next[key] !== before?.[key])
    .map(key => <div class="change" key={key}>
      <strong>{key}</strong>
      {before && <del>{before[key]}</del>}
      <ins>{next[key]}</ins>
    </div>);
}
