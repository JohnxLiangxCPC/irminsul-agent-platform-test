// Run inside the network namespace under test. No host DNS, internet
// targets, Docker socket, or service credentials needed for egress probes.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { connect, createServer } from "node:net";
import { setTimeout as sleep } from "node:timers/promises";

const [operation, ...args] = process.argv.slice(2);
const targets = { provider: 8501, tool: 8502, agent: 8503 };

function probe(host, port) {
  return new Promise(resolve => {
    const socket = connect({ host, port, family: 4 });
    function finish(outcome) {
      socket.destroy();
      resolve(outcome);
    }
    socket.once("connect", () => finish("connected"));
    socket.once("error", e => finish(e.code));
    socket.setTimeout(1200, () => finish("timeout"));
  });
}

if (operation === "canary") {
  for (const port of Object.values(targets)) {
    const server = createServer(socket => {
      if (socket.remoteAddress !== "127.0.0.1") console.log("unexpected connection");
      socket.end();
    });
    await new Promise(resolve => server.listen(port, "0.0.0.0", resolve));
    assert.equal(await probe("127.0.0.1", port), "connected");
  }
  console.log("ready");
} else if (operation === "deny") {
  const [source, phase, canary, runtime, control] = args;
  assert.equal(await probe(...control.split(":")), "connected");
  if (source !== "agent-runtime") targets.runtime = 8320;
  await Promise.all(Object.entries(targets).map(async ([target, port]) => {
    const result = await probe(target === "runtime" ? runtime : canary, port);
    assert.ok(["ENETUNREACH", "EHOSTUNREACH", "EACCES", "timeout"].includes(result));
    console.log(JSON.stringify({ source, target, phase, result, outcome: "denied" }));
  }));
} else if (operation === "task") {
  // No UI or backend is running. This isolated user has only an Agent credential.
  const token = readFileSync("/run/secrets/agent", "utf8").trim();
  const headers = { authorization: "Bearer " + token };
  const url = "http://127.0.0.1:8401/api/v1/tasks";
  const key = crypto.randomUUID();
  const result = await fetch(url, {
    method: "POST", redirect: "error",
    headers: { ...headers, "content-type": "application/json", "idempotency-key": key },
    body: JSON.stringify({ agent_id: "pr-summarizer", input: {
      messageId: key, role: "ROLE_USER", parts: [{ text: "Summarize PR 123." }],
    } }),
  });
  assert.equal(result.status, 202);
  const { task_id: id } = await result.json();
  assert.match(id, /^[a-z0-9-]+$/);
  for (let i = 0; i < 30; i++) {
    const response = await fetch(url + "/" + id, { headers, redirect: "error" });
    assert.equal(response.status, 200);
    const task = await response.json();
    if (task.state === "completed") {
      assert.match(task.answer, /src\/retry\.rs.*five to three/);
      console.log("Signed gateway task completed without Studio or Portal");
      process.exit(0);
    }
    assert.ok(["submitted", "working"].includes(task.state));
    await sleep(500);
  }
  throw new Error("task did not complete");
} else {
  throw new Error("unexpected test");
}
