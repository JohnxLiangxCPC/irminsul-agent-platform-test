import { useState } from "preact/hooks";
import { Plus, Trash2 } from "lucide-preact";
import { paths, validId, type Binding, type Field, type Fields, type Graph, type Scalar } from "./model";

export function Select({
  label,
  value,
  options,
  set,
  empty,
}: {
  label: string;
  value: string;
  options: (string | [string, string])[];
  set: (s: string) => void;
  empty?: string;
}) {
  return (
    <label>
      {label}
      <select aria-label={label} value={value} onChange={(e) => set(e.currentTarget.value)}>
        {empty !== undefined && <option value="">{empty}</option>}
        {options.map((opt) =>
          Array.isArray(opt) ? (
            <option key={opt[0]} value={opt[0]}>
              {opt[1]}
            </option>
          ) : (
            <option key={opt}>{opt}</option>
          ),
        )}
      </select>
    </label>
  );
}
export function Num({
  label,
  value,
  set,
  min = -2147483648,
  max = 2147483647,
}: {
  label: string;
  value: number;
  set: (n: number) => void;
  min?: number;
  max?: number;
}) {
  return (
    <label>
      {label}
      <input
        type="number"
        value={value}
        min={min}
        max={max}
        step="1"
        required
        onInput={(e) => set(e.currentTarget.valueAsNumber)}
      />
    </label>
  );
}
export function Add({ label, keys, add }: { label: string; keys: string[]; add: (name: string) => void }) {
  const [name, set] = useState("");
  return (
    <div class="wf-inline">
      <input
        aria-label={label + "名稱"}
        value={name}
        placeholder="欄位名稱"
        onInput={(e) => set(e.currentTarget.value)}
      />
      <button
        disabled={!validId(name) || keys.includes(name)}
        onClick={() => {
          add(name);
          set("");
        }}
      >
        <Plus />
        {label}
      </button>
    </div>
  );
}
export function Remove({ name, remove }: { name: string; remove: () => void }) {
  return (
    <button class="wf-delete" aria-label={"移除 " + name} onClick={remove}>
      <Trash2 />
    </button>
  );
}
export function ScalarEdit({ label, value, set }: { label: string; value: Scalar; set: (v: Scalar) => void }) {
  if (typeof value === "boolean")
    return (
      <Select label={label} value={String(value)} options={["true", "false"]} set={(v) => set(v === "true")} />
    );
  return typeof value === "number" ? (
    <Num label={label} value={value} set={set} />
  ) : (
    <label>
      {label}
      <input value={value} onInput={(e) => set(e.currentTarget.value)} />
    </label>
  );
}
export function FieldsEdit({
  fields,
  edit,
  label,
}: {
  fields: Fields;
  edit: (next: Fields) => void;
  label: string;
}) {
  const put = (key: string, value: Field) => edit({ ...fields, [key]: value });
  return (
    <details class="wf-details">
      <summary>
        {label} · {Object.keys(fields).length}
      </summary>
      {Object.entries(fields).map(
        ([key, f]) =>
          f && (
            <div class="wf-record" key={key}>
              <div class="wf-inline">
                <strong>{key}</strong>
                <Remove
                  name={key}
                  remove={() => {
                    const copy = { ...fields };
                    delete copy[key];
                    edit(copy);
                  }}
                />
              </div>
              <Select
                label={key + " 型別"}
                value={f.type}
                options={[
                  ["text", "文字"],
                  ["integer", "整數"],
                  ["boolean", "布林"],
                  ["choice", "選項"],
                ]}
                set={(type) =>
                  put(
                    key,
                    type === "integer"
                      ? { type, min: 0, max: 100 }
                      : type === "choice"
                        ? { type, values: ["low", "high"] }
                        : type === "boolean"
                          ? { type }
                          : { type: "text", maxBytes: 1024 },
                  )
                }
              />
              {f.type === "text" && (
                <Num
                  label="位元組上限"
                  value={f.maxBytes}
                  min={1}
                  max={32768}
                  set={(maxBytes) => put(key, { ...f, maxBytes })}
                />
              )}
              {f.type === "integer" && (
                <div class="wf-pair">
                  <Num label="最小值" value={f.min} set={(min) => put(key, { ...f, min })} />
                  <Num label="最大值" value={f.max} set={(max) => put(key, { ...f, max })} />
                </div>
              )}
              {f.type === "choice" && (
                <label>
                  選項，以逗號分隔
                  <input
                    value={f.values.join(",")}
                    onInput={(e) => put(key, { ...f, values: e.currentTarget.value.split(",") })}
                  />
                </label>
              )}
            </div>
          ),
      )}
      <Add
        label="新增欄位"
        keys={Object.keys(fields)}
        add={(name) => put(name, { type: "text", maxBytes: 1024 })}
      />
    </details>
  );
}

type Inputs = Record<string, Binding | undefined>;
export function Mapping({
  input,
  graph,
  id,
  edit,
}: {
  input: Inputs;
  graph: Graph;
  id: string;
  edit: (next: Inputs) => void;
}) {
  const refs = paths(graph, id);
  const put = (key: string, val: Binding) => edit({ ...input, [key]: val });
  return (
    <section class="wf-group">
      <h3>輸入對應</h3>
      {Object.entries(input).map(
        ([key, b]) =>
          b && (
            <div class="wf-record" key={key}>
              <div class="wf-inline">
                <strong>{key}</strong>
                <Remove
                  name={key}
                  remove={() => {
                    const copy = { ...input };
                    delete copy[key];
                    edit(copy);
                  }}
                />
              </div>
              <Select
                label={key + " 來源"}
                value={"from" in b ? b.from : "$" + typeof b.value}
                empty="選擇欄位"
                options={[...refs, ["$string", "固定文字"], ["$number", "固定數字"], ["$boolean", "固定布林"]]}
                set={(v) =>
                  put(
                    key,
                    v.startsWith("$")
                      ? { value: v === "$number" ? 0 : v === "$boolean" ? true : "" }
                      : { from: v },
                  )
                }
              />
              {"value" in b && (
                <ScalarEdit label={key + " 固定值"} value={b.value} set={(value) => put(key, { value })} />
              )}
            </div>
          ),
      )}
      <Add label="新增對應" keys={Object.keys(input)} add={(key) => put(key, { from: "" })} />
    </section>
  );
}
