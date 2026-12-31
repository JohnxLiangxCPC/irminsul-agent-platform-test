"""Opt-in private workflow smoke test against a disposable migrated database."""
from contextlib import ExitStack
import json
import os
import secrets
import shutil
import time
import uuid

from compose import ROOT, Stack, command, request, sql, website


def secret(directory, name, value):
    path = directory / name
    path.write_text(value)
    path.chmod(0o444)


def install(dev, directory):
    # Bootstrap only this new test database. Pass the generated password
    # through stdin, never in process arguments, configuration or logs.
    password = secrets.token_hex(32)
    secret(directory, "workflow.db", password)
    secret(directory, "workflow.key", secrets.token_hex(32))
    secret(directory, "workflow.version", str(uuid.uuid4()))
    command("docker", "exec", "-i", dev.compose("ps", "-q", "postgres"),
            "psql", "-Xq", "-v", "ON_ERROR_STOP=1", "-U", "postgres", "-d", "irminsul",
            stdin=f"""
        CREATE ROLE irminsul_workflow LOGIN IN ROLE irminsul_app PASSWORD '{password}';
        INSERT INTO irminsul.project_roles VALUES
            ('demo','review','author','workflow_approver'), ('demo','review','alice','author'), ('demo','review','workflow-runtime','workflow');
        INSERT INTO irminsul.connections(tenant_id,project_id,slug,secret_ref)
            VALUES ('demo','review','sandbox','secret://fixture') ON CONFLICT DO NOTHING;
        INSERT INTO irminsul.connection_grants
            SELECT 'demo','review',actor_id,id FROM irminsul.connections
            CROSS JOIN (VALUES ('alice'), ('author')) AS actors(actor_id)
            WHERE tenant_id='demo' AND project_id='review' AND slug='sandbox'
            ON CONFLICT DO NOTHING;
    """)


def agent(name, directory):
    image = (ROOT / "deploy/Dockerfile.idp").read_text().splitlines()[0].split()[1]
    command("docker", "run", "--rm", "-i", "--network", name + "_workflow-agent",
            "--user", "node", "--read-only", "--cap-drop", "ALL",
            "-v", f"{directory}/workflow.key:/key:ro", "-v", f"{directory}/workflow.version:/version:ro",
            image, "node", "--input-type=module", stdin=r"""
        import {readFileSync} from "node:fs";
        import {createHmac, randomUUID} from "node:crypto";
        import assert from "node:assert/strict";
        const versionId = readFileSync("/version","utf8");
        const key = Buffer.from(readFileSync("/key","utf8"), "hex");
        const url = "http://workflow-runtime:8330";
        assert.equal((await fetch(url+"/.well-known/agent-card.json")).status,404);
        assert.equal((await fetch(url+"/a2a/workflow",{method:"POST"})).status,401);
        const platformTaskId = randomUUID();
        async function call(method, params) {
          params.metadata = {caller:"agent-gateway", audience:"workflow-runtime", tenant:"demo",
            project:"review", subject:"alice", deployment:"workflow-private", environment:"sandbox",
            versionId, platformTaskId, expiresAt:Math.floor(Date.now()/1000)+120};
          const body = JSON.stringify({id:"private", jsonrpc:"2.0", method, params});
          const signature = createHmac("sha256",key).update("POST /a2a/workflow\nA2A-Version: 1.0\n"+body).digest("hex");
          const response = await fetch(url+"/a2a/workflow", {method:"POST", body,
            headers:{"Content-Type":"application/json", "A2A-Version":"1.0", Authorization:"Fixture-HMAC "+signature}});
          assert.equal(response.status,200);
          return (await response.json()).result;
        }
        const {task:{id}} = await call("SendMessage",{message:{role:"ROLE_USER",messageId:randomUUID(),
          parts:[{text:JSON.stringify({brief:"Private synthetic guide"})}]}});
        for(let i=0;i<100;i++){
          const task = await call("GetTask",{id});
          if(task.status.state==="TASK_STATE_COMPLETED"){
            assert.equal(JSON.parse(task.artifacts[0].parts[0].text).draft,"Recovery guide 3");
            process.exit(0);
          }
          await new Promise(resolve=>setTimeout(resolve,200));
        }
        process.exit(1);
    """)


def studio(dev):
    dev.compose("up", "-d", "--wait", "--no-deps", "--build", "test-idp", "api", "studio")
    directory = ROOT / ".deploy" / dev.name
    headers = website("studio", directory) | {"content-type": "application/json"}
    base = "/api/v1/workflows"

    def call(path, data=None, method=None, **extra):
        response, body = request("studio", directory, base + path, headers | extra,
                                 body=data, method=method)
        assert response["cache-control"] == "no-store"
        return json.loads(body)

    def wait(path, ready):
        for _ in range(100):
            view = call(path)
            if ready(view):
                return view
            time.sleep(0.2)
        raise RuntimeError("Workflow projection timed out")

    draft = "/drafts/pr-risk"
    document = (ROOT / "spec/fixtures/workflows/pr-risk.json").read_bytes().ljust(128 * 1024)
    key = {"Idempotency-Key": str(uuid.uuid4()), "If-Match": '"0"'}
    assert call("/check", document)["valid"]
    assert call(draft, document, "PUT", **key)["revision"] == 1
    frozen = call(draft + "/register", b"", **{"If-Match": '"1"'})
    registered = wait(draft, lambda rows: rows[0]["state"] == "registered")
    assert registered[0]["candidate"] == frozen["candidate"]
    task = call("/candidates/" + frozen["candidate"] + "/tests",
                json.dumps({"input": {"number": 123, "repository": "demo/review"}, "scenario": "default"}),
                **{"Idempotency-Key": str(uuid.uuid4())})
    final = wait("/tests/" + task["task_id"], lambda row: row["phase"] not in ("queued", "working"))
    assert final["phase"] == "succeeded"
    assert final["activity"]["result"]["status"] == "manual review required"
    assert sql(dev, "SELECT count(*) FROM irminsul.workflow_runs WHERE subject='author'") == "1"
    print("W02 Studio OIDC author tested a private PR workflow across isolated projects", flush=True)


def exercise():
    name = "irminsul-w02-" + secrets.token_hex(6)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("COMPOSE_", "IRMINSUL_", "WORKFLOW_"))}
    dev = Stack("development", name, ROOT, env | {
        "COMPOSE_FILE": "deploy/compose.yaml", "COMPOSE_PROJECT_NAME": name,
        "COMPOSE_PROFILES": "development", "COMPOSE_ENV_FILES": "deploy/env.development",
    })
    name += "-worker"
    directory = ROOT / ".deploy" / name
    worker = Stack("workflow", name, ROOT, env | {
        "COMPOSE_FILE": "deploy/workflow.yaml", "COMPOSE_PROJECT_NAME": name, "COMPOSE_PROFILES": "workflow",
    })
    with ExitStack() as cleanup:
        assert not (directory.parent / dev.name).exists()
        dev.preflight()
        cleanup.callback(shutil.rmtree, directory.parent / dev.name)
        cleanup.callback(dev.down)
        dev.compose("up", "-d", "--wait", "--no-build", "postgres")
        dev.compose("run", "--rm", "--no-deps", "migrate")
        directory.mkdir(mode=0o700)
        cleanup.callback(shutil.rmtree, directory)
        install(dev, directory)
        assert worker.compose("config", "--services") == "workflow-runtime"
        cleanup.callback(worker.down)
        worker.compose("create", "--build")
        worker.peer(cleanup, "workflow-db", dev, "postgres")
        worker.compose("up", "-d", "--wait", "--no-build")
        info = json.loads(command("docker", "inspect", worker.compose("ps", "-q", "workflow-runtime")))[0]
        assert info["HostConfig"]["ReadonlyRootfs"] and info["Config"]["User"] == "65532:65532"
        assert not info["NetworkSettings"]["Ports"]
        networks = set(info["NetworkSettings"]["Networks"])
        assert networks == {name + "_workflow-db", name + "_workflow-agent"}
        for network in networks:
            assert json.loads(command("docker", "network", "inspect", network))[0]["Internal"]
        agent(name, directory)
        assert sql(dev, "SELECT state,revision FROM irminsul.workflow_runs") == "succeeded|12"
        assert sql(dev, "SELECT count(*) FROM irminsul.workflow_transitions WHERE reason='return'") == "2"
        assert sql(dev, "SELECT count(*) FROM irminsul.workflow_attempts WHERE gateway='llm'") == "7"
        print("W02 private workflow completed 12 visits, 2 returns and 7 fixture model calls", flush=True)
        studio(dev)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("assertions required")
    exercise()
