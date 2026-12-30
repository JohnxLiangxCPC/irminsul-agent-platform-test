"""V15 and V26. Faults apply only to the disposable project created here."""
from contextlib import ExitStack
from pathlib import Path
from tempfile import TemporaryDirectory
import json
import os
import secrets
import shutil
import subprocess
import time

from compose import ROOT, SERVICES, Stack, address, answer, command, portal_task, ready, request, sql, submit, website


def elapsed(start):
    return round(time.monotonic() - start, 3)


def wait_for(check, description, seconds=40):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = check()
        if value:
            return value
        time.sleep(0.25)
    raise TimeoutError(description)


def expect_refusal(dev, *args, reason=None):
    result = subprocess.run(["docker", "compose", *args], env=dev.env, cwd=ROOT,
                            capture_output=True, text=True, timeout=90)
    assert result.returncode > 0, "expected a failed command"
    if reason:
        assert reason in result.stderr, "unexpected refusal"


def replicas(dev):
    ids = dev.compose("ps", "-q", "agent-runtime").splitlines()
    assert len(ids) == 2 and len(set(ids)) == 2
    return {address(cid, dev.name + "_runtime-db"): cid for cid in ids}


def start(dev):
    dev.compose("up", "-d", "--no-build", "--scale", "agent-runtime=2")
    ready(dev.compose, "development", replicas=2)
    assert len(replicas(dev)) == 2


def migration(dev):
    # Deny schema creation on an empty installation. Confirm the actual
    # failed job and persisted fence before repairing that single permission.
    dev.compose("up", "-d", "--wait", "--no-build", "postgres")
    sql(dev, "REVOKE CREATE ON DATABASE irminsul FROM irminsul_migrator")
    expect_refusal(dev, "up", "-d", "--no-build")
    def stopped():
        running = dev.compose("ps", "--services", "--status", "running").splitlines()
        return not (set(running) & (SERVICES["full"] - {"postgres"}))
    wait_for(stopped, "local migration fence did not stop applications", 15)
    ids = dev.compose("ps", "--all", "-q").splitlines()
    blocked = set()
    for item in json.loads(command("docker", "inspect", *ids)):
        name = item["Config"]["Labels"]["com.docker.compose.service"]
        if name == "migrate":
            assert item["State"]["Status"] == "exited" and item["State"]["ExitCode"] == 1
            assert "release migration failed" in dev.compose("logs", "--no-color", "migrate")
            blocked.add(name)
        elif name in SERVICES["full"] - {"postgres"}:
            if item["State"]["Status"] != "created":
                assert name not in ("portal", "studio") and item["State"]["ExitCode"] == 1
                assert "local migration incomplete" in dev.compose("logs", "--no-color", name)
            blocked.add(name)
    assert blocked == SERVICES["full"] - {"postgres"}
    assert sql(dev, "SELECT NOT ready AND to_regnamespace('irminsul') IS NULL FROM public.installation") == "t"
    begin = time.monotonic()
    sql(dev, "GRANT CREATE ON DATABASE irminsul TO irminsul_migrator")
    start(dev)
    print("Migration failure blocked all applications, repaired to healthy in", elapsed(begin), "s", flush=True)


def isolation(dev):
    # The live adapter is disabled. Exercise entrypoints even with the
    # development credential mounts present and preflight omitted.
    for service, binary, args in [
        ("api", "api", ["container", "studio"]),
        ("portal-api", "api", ["container", "portal"]),
        ("agent-runtime", "agent-runtime", ["container"]),
        ("publisher", "publisher", ["container"]),
        ("migrate", "api", ["migrate"]),
    ]:
        if service == "migrate":
            # Same API binary. Do not start a second migration job.
            service = "api"
        expect_refusal(dev, "exec", "-T", "-e", "BOUNDARY=external", "-e", "IRMINSUL_MODE=full",
                       service, "/usr/local/bin/" + binary, *args, reason="external adapters are unverified")
    for service, binary in (("mock-gateway", ["/usr/local/bin/mock-gateway"]),
                            ("test-idp", ["node", "/srv/test-idp.mjs"])):
        expect_refusal(dev, "exec", "-T", "-e", "IRMINSUL_MODE=full", service, *binary, reason="development only")
    dev.preflight(reject=True, LLM_URL="https://provider.invalid")
    dev.preflight(reject=True, MCP_URL="https://tool.invalid")
    with TemporaryDirectory() as tmp:
        override = Path(tmp) / "shared.yaml"
        override.write_text(f"volumes:\n  data:\n    name: {dev.name}_full_data\n")
        dev.preflight("-f", str(ROOT / "deploy/compose.yaml"), "-f", str(override), reject=True)
    print("Rejected external mode, fixture identities outside development, live URLs and shared storage", flush=True)


def stable_ids(dev):
    # Return identifiers to the test only. Never export event payloads or credentials.
    result = sql(dev, """
        SELECT json_build_array(
          (SELECT json_agg(ARRAY[ref::text,platform_task_id] ORDER BY ref) FROM irminsul.portal_tasks),
          (SELECT json_agg(ARRAY[t.platform_task_id,t.id::text,r.id::text,r.state] ORDER BY t.id)
             FROM irminsul.runtime_tasks t JOIN irminsul.runs r ON r.runtime_task_id=t.id),
          (SELECT json_agg(ARRAY[run_id::text,operation_id::text,state] ORDER BY operation_id) FROM irminsul.steps),
          (SELECT json_agg(event_id ORDER BY event_id) FROM irminsul.audit_events),
          (SELECT json_agg(event_id ORDER BY event_id) FROM irminsul.outbox))
    """)
    portal, runtime, steps, events, pending = json.loads(result)
    assert len(portal) == len(runtime) == 2 and len(steps) == 4
    assert {row[1] for row in portal} == {row[0] for row in runtime}
    assert sorted(row[3] for row in runtime) == ["completed", "unknown"]
    assert events and events == pending
    return result


def interrupt(dev, directory, headers, dispatched):
    nodes = replicas(dev)
    # Pause one transaction before its first intent commits, or after the
    # reply arrives but before the resolution commits. Never add test hooks
    # to the runtime or to a network-facing endpoint.
    operation = "UPDATE" if dispatched else "INSERT"
    sql(dev, f"""
        CREATE FUNCTION public.pause_first() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          PERFORM pg_sleep(8);
          RETURN NEW;
        END $$;
        CREATE TRIGGER pause_first BEFORE {operation} ON irminsul.steps
          FOR EACH ROW WHEN (NEW.ordinal=1 AND NEW.lease_epoch=1) EXECUTE FUNCTION public.pause_first();
    """)
    reference = submit(directory, headers)
    client = wait_for(lambda: sql(dev, """
        SELECT host(client_addr) FROM pg_stat_activity
        WHERE datname=current_database() AND usename='irminsul_runtime' AND wait_event='PgSleep'
    """), "no worker at requested transaction boundary", 12)
    assert client in nodes, "paused worker must be a replica from this installation"
    committed = sql(dev, """
        SELECT count(*) FROM irminsul.steps s JOIN irminsul.runs r ON r.id=s.run_id
        WHERE r.state='running' AND r.lease_epoch=1 AND s.state='intent'
    """)
    assert int(committed) == int(dispatched)
    begin = time.monotonic()
    victim = nodes[client]
    command("docker", "kill", victim)
    assert command("docker", "inspect", "-f", "{{.State.ExitCode}}", victim) == "137"
    sql(dev, "DROP TRIGGER pause_first ON irminsul.steps; DROP FUNCTION public.pause_first()")
    # Do not trigger reconciliation from the read API. The surviving worker
    # must finish the recovery before the old replica comes back.
    final = "unknown" if dispatched else "completed"
    wait_for(lambda: sql(dev, f"SELECT count(*) FROM irminsul.runs WHERE state='{final}'") == "1",
             "surviving runtime failed to reconcile")
    duration = elapsed(begin)
    check = sql(dev, f"""
        WITH run AS (SELECT * FROM irminsul.runs WHERE state='{final}'),
             evidence AS (SELECT e.* FROM irminsul.audit_events e JOIN run r ON e.run_id=r.id::text),
             actions AS (SELECT s.* FROM irminsul.steps s JOIN run r ON s.run_id=r.id)
        SELECT (SELECT lease_epoch FROM run),
               count(*) FILTER (WHERE event_type='run_claimed'),
               count(*) FILTER (WHERE event_type IN ('run_completed','run_failed','run_cancelled','run_unknown')),
               count(*) FILTER (WHERE event_type='run_{final}'),
               count(*) FILTER (WHERE event_type='model_intent'),
               count(*) FILTER (WHERE event_type='read_intent'),
               count(*) FILTER (WHERE event_type='step_resolved' AND reason_code='worker_lost'),
               (SELECT count(*) FROM actions),
               (SELECT count(*) FROM actions a JOIN run r ON a.run_id=r.id
                  WHERE a.lease_epoch=r.lease_epoch AND a.state='{final}'
                  AND (SELECT count(*) FROM evidence e WHERE e.operation_id=a.operation_id::text
                       AND e.event_type='step_resolved' AND e.outcome=a.state)=1)
        FROM evidence
    """)
    if dispatched:
        assert check == "1|1|1|1|1|0|1|1|1", "unconfirmed attempt was repeated or lost"
        status = json.loads(request("portal", directory, "/portal/v1/tasks/" + reference, headers)[1])
        assert status["status"] == "unknown" and "answer" not in status
    else:
        assert check == "2|2|1|1|2|1|0|3|3", "fenced takeover did not complete exactly once"
        answer(directory, headers, reference)
    print("Replica interruption", operation, "reconciled as", final, "in", duration, "s", flush=True)
    command("docker", "start", victim)
    ready(dev.compose, "development", replicas=2)


def restart(dev, directory, headers):
    expected = stable_ids(dev)
    dev.compose("stop", "--timeout", "8", "postgres")
    portal_task(directory, headers, expected=503)
    begin = time.monotonic()
    dev.compose("start", "postgres")
    wait_for(lambda: dev.compose("ps", "--status", "running", "-q", "postgres") and
             dev.compose("exec", "-T", "postgres", "sh", "-c",
                         "pg_isready -q -h 127.0.0.1 -U postgres -d irminsul && echo ready || true") == "ready",
             "PostgreSQL restart")
    ready(dev.compose, "development", replicas=2)
    assert stable_ids(dev) == expected, "postgres restart changed durable records"
    request("portal", directory, "/portal/v1/me", headers)
    print("Database restart to authenticated read in", elapsed(begin), "s", flush=True)

    expected = stable_ids(dev)
    volume = dev.name + "_development_data"
    created = command("docker", "volume", "inspect", "-f", "{{.CreatedAt}}", volume)
    dev.compose("down", "--timeout", "5")
    assert command("docker", "volume", "inspect", "-f", "{{.CreatedAt}}", volume) == created
    begin = time.monotonic()
    dev.preflight()
    start(dev)
    assert stable_ids(dev) == expected, "down/up changed task, operation, audit or outbox IDs"
    print("Named volume restart with identical durable IDs in", elapsed(begin), "s", flush=True)
    # The gateway has a new in-memory namespace. An old task cannot be
    # relabelled or dispatched by booting the services again.
    fresh = website("portal", directory)
    portal_task(directory, fresh)
    assert sql(dev, "SELECT count(*) FROM irminsul.runs") == "3"
    assert sql(dev, "SELECT count(*) FROM irminsul.audit_events WHERE event_type='run_completed'") == "2"
    return fresh


def rotate_ingress(dev, directory, headers):
    # Rotate the signing key only in this new development project. Both
    # consumers load the file once at boot. Keep the gateway on the old
    # key for one negative test after replacing both runtime replicas.
    assert directory == ROOT / ".deploy" / dev.name and dev.mode == "development"
    assert dev.name.startswith("irminsul-v26-") and not directory.is_symlink()
    assert sql(dev, "SELECT count(*) FROM irminsul.runs WHERE state IN ('queued','running')") == "0"

    def runs():
        rows = json.loads(sql(dev, """
            SELECT json_agg(ARRAY[id::text,state,lease_epoch::text]) FROM irminsul.runs
        """))
        return {tuple(row) for row in rows}

    before = runs()
    assert len(before) == 3
    prior = set(replicas(dev).values())
    gateway = dev.compose("ps", "-q", "mock-gateway")
    begin = time.monotonic()
    replacement = directory / "ingress.next"
    with replacement.open("x") as f:
        f.write(secrets.token_hex(32))
    replacement.chmod(0o444)
    replacement.replace(directory / "ingress")
    dev.preflight()

    def replace(service, *args):
        dev.compose("up", "-d", "--no-build", "--no-deps", "--force-recreate", *args, service)
        ready(dev.compose, "development", replicas=2)

    replace("agent-runtime", "--scale", "agent-runtime=2")
    current = set(replicas(dev).values())
    assert current.isdisjoint(prior) and dev.compose("ps", "-q", "mock-gateway") == gateway
    assert json.loads(submit(directory, headers, expected=403)) == {"code": "denied"}
    assert "ingress rejection Unauthenticated" in dev.compose("logs", "--no-color", "agent-runtime")
    assert runs() == before
    assert sql(dev, """
        SELECT count(*) FROM irminsul.audit_events e
        JOIN irminsul.outbox USING (tenant_id,project_id,event_id)
        WHERE e.reason_code='gateway_denied' AND e.outcome='denied'
    """) == "1"
    replace("mock-gateway")
    assert dev.compose("ps", "-q", "mock-gateway") != gateway
    assert set(replicas(dev).values()) == current
    portal_task(directory, headers)
    after = runs()
    assert before < after and len(after) == 4
    assert [state for _, state, _ in after - before] == ["completed"]
    print("F12 ingress rotation rejected the old signer without admission and completed one fresh PR in",
          elapsed(begin), "s", flush=True)


def exercise():
    name = "irminsul-v26-" + secrets.token_hex(6)
    directory = ROOT / ".deploy" / name
    assert not directory.exists()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("COMPOSE_", "IRMINSUL_"))}
    dev = Stack("development", name, ROOT, env | {
        "COMPOSE_FILE": "deploy/compose.yaml", "COMPOSE_PROJECT_NAME": name,
        "COMPOSE_PROFILES": "development", "COMPOSE_ENV_FILES": "deploy/env.development",
    })
    with ExitStack() as cleanup:
        dev.preflight()
        cleanup.callback(shutil.rmtree, directory)
        cleanup.callback(dev.down)
        migration(dev)
        isolation(dev)
        headers = website("portal", directory)
        interrupt(dev, directory, headers, dispatched=False)
        interrupt(dev, directory, headers, dispatched=True)
        fresh = restart(dev, directory, headers)
        rotate_ingress(dev, directory, fresh)
        print("V15 replica checks and V26 passed", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("assertions required")
    exercise()
