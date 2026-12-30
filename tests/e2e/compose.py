"""V14, V24 and V25. Start real containers using private credentials and fixture peers only."""
from contextlib import ExitStack
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPSConnection
from pathlib import Path
from ipaddress import IPv4Address
from tempfile import TemporaryDirectory
from urllib.parse import urlsplit
import json
import os
import secrets
import shutil
import socket
import ssl
import subprocess
import sys
import time
import uuid

ROOT = Path(__file__).resolve().parents[2]
PREFLIGHT = ROOT / "deploy/preflight.sh"
SERVICES = {
    "studio": {"studio", "api", "publisher"},
    "portal": {"portal", "portal-api"},
    "runtime": {"agent-runtime"},
}
SERVICES["full"] = set.union(*SERVICES.values(), {"postgres", "migrate"})
SERVICES["development"] = SERVICES["full"] | {"mock-gateway", "test-idp"}
PORTS = {"studio": 8310, "portal": 8321}


def command(*args, cwd=ROOT, env=None, reject=False, stdin=None):
    p = subprocess.run(args, cwd=cwd, env=env, capture_output=True, text=True, input=stdin, timeout=200)
    if reject:
        assert p.returncode != 0 and "Preflight refused" in p.stderr, "bad configuration accepted"
    elif p.returncode:
        # The resolved configuration, Docker metadata and OIDC flow are private.
        if "address pool" in p.stderr.lower():
            raise RuntimeError("Docker network address pool exhausted")
        raise RuntimeError(f"{Path(args[0]).name} {args[1]} failed, exit {p.returncode}")
    return p.stdout.strip()


def request(site, directory, path, headers=None, expected=200, body=None, *, method=None):
    port = PORTS.get(site, 8310)
    ca = directory / ("portal.crt" if site == "portal" else "studio.crt")
    # The gateway client has ten seconds to report an unreachable peer.
    deadline = 16 if expected == 503 else 8
    conn = HTTPSConnection(site + ".localhost", port, context=ssl.create_default_context(cafile=ca), timeout=deadline)
    # Pin the socket to loopback but still verify the certificate and Host.
    conn._create_connection = lambda *args, **kw: socket.create_connection(("127.0.0.1", port), timeout=deadline)
    try:
        conn.request(method or ("GET" if body is None else "POST"), path, body=body, headers=headers or {})
        response = conn.getresponse()
        body = response.read()
        assert response.status == expected, f"{site} expected HTTP {expected}, got {response.status}"
        return response.headers, body
    finally:
        conn.close()


def website(site, directory, issuer=None):
    def get(path, **kw):
        return request(site, directory, path, **kw)
    assert ("Irminsul " + site.title()).encode() in get("/")[1]
    assert get("/app.js")[1] == (ROOT / ("dashboard" if site == "studio" else "portal") / "dist/app.js").read_bytes()
    prefix = "/api/v1/" if site == "studio" else "/portal/v1/"
    get(prefix + "me", expected=401)
    get("/portal/v1/me" if site == "studio" else "/api/v1/me", expected=404)
    start = get("/auth/login?provider=test", expected=303)[0]
    target = urlsplit(start["location"])
    assert target.netloc == "idp.localhost:8310" and target.path == "/authorize"
    if issuer:
        # Simulate the separately hosted login ingress with Studio offline.
        # The browser code and state travel through stdin, never arguments.
        redirect = command("docker", "exec", "-i", issuer, "node", "--input-type=module", "-e", """
            import { text } from "node:stream/consumers";
            const reply = await fetch("http://127.0.0.1:8400/authorize?" + await text(process.stdin),
                                      {redirect:"manual"});
            if (reply.status !== 303) process.exit(1);
            console.log(reply.headers.get("location"));
        """, stdin=target.query)
    else:
        redirect = request("idp", directory, "/authorize?" + target.query, expected=303)[0]["location"]
    callback = urlsplit(redirect)
    assert callback.netloc == f"{site}.localhost:{PORTS[site]}" and callback.path == "/auth/callback"
    cookie = start["set-cookie"].split(";")[0]
    signed = get("/auth/callback?" + callback.query, headers={"cookie": cookie}, expected=303)[0]
    session = next(c.split(";")[0] for c in signed.get_all("set-cookie")
                   if c.startswith("__Host-irminsul-" + site + "="))
    me = json.loads(get(prefix + "me", headers={"cookie": session})[1])
    assert me["workspace"] == "review" and me["displayName"] == site.title() + " tester"
    headers = {"cookie": session, "x-csrf-token": me["csrfToken"], "origin": f"https://{site}.localhost:{PORTS[site]}"}
    if site == "portal":
        catalog = json.loads(get(prefix + "agents", headers=headers)[1])
        assert catalog["agents"][0]["id"] == "pr-summarizer"
    return headers


def draft(directory, headers):
    definition = (ROOT / "spec/fixtures/pr-summarizer.yaml").read_bytes().replace(
        b"name: pr-summarizer", b"name: split-review")
    request("studio", directory, "/api/v1/agents", headers | {"idempotency-key": str(uuid.uuid4())},
            expected=201, body=definition)


def skill_import(directory, headers):
    # Exercise both proxy and API limits using a valid package padded with JSON whitespace.
    sample = (ROOT / "spec/fixtures/skills/code-review.json").read_bytes()
    package = sample.ljust(128 * 1024)
    path = "/api/v1/skills/imports/api"
    def post(route, payload, status):
        proof = headers | {"idempotency-key": str(uuid.uuid4()), "content-type": "application/json"}
        return request("studio", directory, route, proof, expected=status, body=payload)[1]
    post("/api/v1/agents", package[:65537], 413)
    post(path, package + b" ", 413)
    receipt = json.loads(post(path, package, 201))
    assert receipt["source"] == "api" and receipt["revision"] == 1
    assert receipt["digest"] == "sha256:1164a13f6398ccb9d526dfee8e1063c8425a1dce3bb5f4e086f1caad4986e940"
    draft = request("studio", directory, "/api/v1/skills/code-review/draft", headers)[1]
    assert json.loads(draft)["package"] == json.loads(sample)


def submit(directory, headers, expected=202):
    path = "/portal/v1/tasks"
    post = headers | {"content-type": "application/json", "idempotency-key": str(uuid.uuid4())}
    payload = json.dumps({"agentId": "pr-summarizer", "input": "Summarize PR 123."})
    result = request("portal", directory, path, post, expected, payload)[1]
    if expected != 202:
        return result
    return json.loads(result)["ref"]


def portal_task(directory, headers, expected=202):
    result = submit(directory, headers, expected)
    if expected != 202:
        return result
    return answer(directory, headers, result)


def answer(directory, headers, reference):
    for _ in range(30):
        task = json.loads(request("portal", directory, "/portal/v1/tasks/" + reference, headers)[1])
        if task["status"] == "completed":
            assert "src/retry.rs" in task["answer"] and "five to three" in task["answer"]
            return
        assert task["status"] in ("pending", "working"), "unexpected task state"
        time.sleep(0.5)
    raise TimeoutError("Portal task incomplete")


def ready(compose, mode, timeout=95, replicas=1):
    required = SERVICES[mode] | {f"agent-runtime-{i}" for i in range(2, replicas + 1)}
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        ids = compose("ps", "--all", "--quiet").splitlines()
        assert len(ids) == len(required), "unexpected container count"
        info = json.loads(command("docker", "inspect", *ids))
        statuses = {}
        for item in info:
            service = item["Config"]["Labels"]["com.docker.compose.service"]
            if service == "agent-runtime" and replicas > 1:
                number = item["Config"]["Labels"]["com.docker.compose.container-number"]
                if number != "1":
                    service += "-" + number
            state = item["State"]
            if service == "migrate":
                if state["Status"] == "exited":
                    assert state["ExitCode"] == 0, "migration failed"
                    statuses[service] = "exit=0"
                continue
            assert state["Status"] not in ("exited", "dead"), f"{service} failed to start"
            health = state.get("Health", {}).get("Status")
            if health != "healthy":
                continue
            ports = {key: values for key, values in item["NetworkSettings"]["Ports"].items() if values}
            expected = {}
            if service in PORTS:
                expected["8443/tcp"] = [{"HostIp": "127.0.0.1", "HostPort": str(PORTS[service])}]
            assert ports == expected, "unexpected published ports"
            assert item["Config"]["User"] not in ("", "0", "root")
            if service != "postgres":
                assert item["HostConfig"]["ReadonlyRootfs"]
            statuses[service] = health + (f"@127.0.0.1:{PORTS[service]}" if service in PORTS else "")
        if set(statuses) == required:
            print(mode, " ".join(f"{s}={statuses[s]}" for s in sorted(statuses)), flush=True)
            return
        time.sleep(1)
    raise TimeoutError("not healthy: " + ", ".join(sorted(required - set(statuses))))


def runtime(compose):
    # Test the real private listener from its network namespace.
    for verb, path, status in [("GET", "/livez", "200"), ("GET", "/readyz", "200"),
                               ("POST", "/a2a/pr-summarizer", "401")]:
        compose("exec", "-T", "agent-runtime", "/bin/bash", "-ec",
                "exec 3<>/dev/tcp/127.0.0.1/8320; " +
                f"printf '{verb} {path} HTTP/1.0\\r\\nContent-Length: 0\\r\\n\\r\\n' >&3; " +
                f'read -r proto code rest <&3; test "$code" = {status}')


class Stack:
    def __init__(self, mode, project, cwd, env, options=()):
        self.mode = mode
        self.name = project
        self.cwd = cwd
        self.env = env
        self.options = options

    def compose(self, *args):
        return command("docker", "compose", *self.options, *args, cwd=self.cwd, env=self.env)

    def preflight(self, *options, reject=False, **override):
        result = command("bash", PREFLIGHT, *self.options, *options,
                         env=self.env | override, cwd=self.cwd, reject=reject)
        if not reject:
            print(result, flush=True)
            assert set(self.compose("config", "--services").splitlines()) == SERVICES[self.mode]

    def down(self):
        self.compose("down", "--timeout", "5", "--volumes")

    def stop_web(self):
        self.compose("stop", "--timeout", "5", *sorted(SERVICES[self.mode] & PORTS.keys()))

    def peer(self, stack, network, source, service):
        net = f"{self.name}_{network}"
        container = source.compose("ps", "--quiet", service)
        command("docker", "network", "connect", "--alias", service, net, container)
        stack.callback(command, "docker", "network", "disconnect", net, container)

    def boot(self, directory, build=False, issuer=None):
        self.compose("up", "-d", *(["--build"] if build else []))
        if self.mode == "development":
            print(command("bash", ROOT / "tests/e2e/wait_ready.sh", env=self.env), flush=True)
        else:
            ready(self.compose, self.mode)
        self.sessions = {site: website(site, directory, issuer)
                         for site in sorted(SERVICES[self.mode] & PORTS.keys())}
        if "agent-runtime" in SERVICES[self.mode]:
            runtime(self.compose)
        print(self.mode, "role checks passed", flush=True)



def client(network, operation, *args, mounts=(), detached=False):
    image = (ROOT / "deploy/Dockerfile.idp").read_text().splitlines()[0].split()[1]
    script = ROOT / "tests/e2e/boundaries.mjs"
    return command("docker", "run", *(["-d"] if detached else ["--rm"]), "--read-only", "--user", "node",
                   "--cap-drop", "ALL", "--network", network, "--mount", f"type=bind,src={script},dst=/test.mjs,ro",
                   *mounts, image, "node", "/test.mjs", operation, *args)


def address(container, network):
    networks = json.loads(command("docker", "inspect", "--format", "{{json .NetworkSettings.Networks}}", container))
    ip = networks[network]["IPAddress"]
    assert IPv4Address(ip).is_private
    return ip


def sql(dev, statement):
    return dev.compose("exec", "-T", "postgres", "psql", "-XAtq", "-v", "ON_ERROR_STOP=1",
                       "-U", "postgres", "-d", "irminsul", "-c", statement)


def stale(dev, directory):
    # Only the disposable installation created by this test is modified.
    latest = int(sql(dev, "SELECT max(version) FROM public._sqlx_migrations"))
    try:
        sql(dev, f"UPDATE public._sqlx_migrations SET success=false WHERE version={latest}")
        for role, port in [("api", 8311), ("portal-api", 8322), ("agent-runtime", 8320)]:
            dev.compose("exec", "-T", role, "/bin/bash", "-ec",
                        f"exec 3<>/dev/tcp/127.0.0.1/{port}; printf 'GET /readyz HTTP/1.0\\r\\n\\r\\n' >&3; "
                        'read -r proto code rest <&3; test "$code" = 503')
        request("studio", directory, "/api/v1/me", dev.sessions["studio"], expected=503)
        portal_task(directory, dev.sessions["portal"], expected=503)
        assert sql(dev, "SELECT count(*) FROM irminsul.runs") == "0"
    finally:
        sql(dev, f"UPDATE public._sqlx_migrations SET success=true WHERE version={latest}")
    runtime(dev.compose)
    print("Stale storage blocked three readiness probes and protected traffic, zero runs", flush=True)


def denied(dev, canary, phase):
    def container(service):
        return dev.compose("ps", "-q", service)
    listener = address(container("agent-runtime"), dev.name + "_workload")

    def check(role):
        # Require an independent successful socket in the same namespace.
        db = {"api": "studio", "publisher": "publisher", "portal-api": "portal", "agent-runtime": "runtime"}
        control = "127.0.0.1:8080" if role in PORTS else (
            address(container("postgres"), f"{dev.name}_{db[role]}-db") + ":5432")
        result = client("container:" + container(role), "deny", role, phase, canary, listener, control)
        events = [json.loads(line) for line in result.splitlines()]
        expected = {"provider", "agent", "tool"} | (set() if role == "agent-runtime" else {"runtime"})
        assert {e["target"] for e in events if e["outcome"] == "denied"} == expected
        return result

    roles = ("studio", "api", "portal", "portal-api", "publisher", "agent-runtime")
    with ThreadPoolExecutor(max_workers=3) as probes:
        for result in probes.map(check, roles):
            print(result, flush=True)


def boundaries(dev, directory):
    stale(dev, directory)
    # Test each listener's rejection of valid credentials for another audience.
    dev.compose("exec", "-T", "mock-gateway", "/bin/bash", "-ec", r"""
        for port in 8401 8402 8403 8404; do
            case "$port" in
                8401) scope=workload; path=/api/v1/agents ;;
                8402) scope=management; path=/v1/models ;;
                8403) scope=agent; path=/mcp/engineering ;;
                8404) scope=workload; path=/admin/v1/orgs/demo/projects/review/agents ;;
            esac
            exec 3<>/dev/tcp/127.0.0.1/$port
            printf 'GET %s HTTP/1.0\r\nAuthorization: Bearer %s\r\n\r\n' "$path" "$(cat /run/secrets/$scope)" >&3
            read -r proto code rest <&3
            test "$code" = 401
        done
    """)
    print("Four gateway listeners rejected wrong-scope credentials", flush=True)
    net = dev.name + "-canary"
    with ExitStack() as cleanup:
        command("docker", "network", "create", "--internal", net)
        cleanup.callback(command, "docker", "network", "rm", net)
        container = client(net, "canary", detached=True)
        cleanup.callback(command, "docker", "rm", "-f", container)
        for _ in range(40):
            if command("docker", "logs", container) == "ready":
                break
            time.sleep(0.25)
        else:
            raise TimeoutError("canary not ready")
        canary = address(container, net)
        denied(dev, canary, "online")
        dev.compose("stop", "--timeout", "2", "mock-gateway")
        failure = portal_task(directory, dev.sessions["portal"], expected=503)
        assert json.loads(failure)["code"] == "discovery_failed"
        denied(dev, canary, "outage")
        assert sql(dev, "SELECT count(*) FROM irminsul.runs") == "0"
        assert command("docker", "logs", container) == "ready"
        print("V14 passed, 46 denials, no upstream connections or fallback runs", flush=True)
    dev.compose("start", "mock-gateway")
    ready(dev.compose, "development")


def rejects(dev):
    dev.preflight(reject=True, COMPOSE_PROFILES="*")
    dev.preflight(reject=True, COMPOSE_PROFILES="development,full")
    dev.preflight("--profile", "portal", reject=True)
    dev.preflight(reject=True, BOUNDARY="external")
    dev.preflight(reject=True, AGENT_URL="https://external.invalid")
    dev.preflight(reject=True, MANAGEMENT_URL="")
    dev.preflight(reject=True, API_VERSION="latest")
    dev.preflight(reject=True, DB_HOST="external.invalid")
    dev.preflight(reject=True, OPENAI_API_KEY="synthetic-placeholder")
    with TemporaryDirectory() as tmp:
        override = Path(tmp) / "extra.yaml"
        for change in (
            'ports: ["127.0.0.1:8380:8311"]', 'networks: [workload]', 'secrets: [management]',
            'volumes: ["/tmp:/unexpected:ro"]', 'environment: {CELESTIA_API_KEY: placeholder}',
            'environment: {HTTPS_PROXY: "http://proxy.invalid"}', 'cap_add: [NET_ADMIN]',
        ):
            override.write_text("services:\n  api:\n    " + change + "\n")
            dev.preflight("-f", str(ROOT / "deploy/compose.yaml"), "-f", str(override), reject=True)
    print("Rejected invalid profiles, endpoints, networks, capabilities, credentials, mounts and ports", flush=True)


def exercise():
    print(command("docker", "compose", "version"), flush=True)
    project = "irminsul-v24-" + secrets.token_hex(6)
    directory = ROOT / ".deploy" / project
    assert not directory.exists()
    # Do not inherit the user's profile or endpoint choices. The runner
    # generates only the synthetic environment used by these installations.
    env = {k: v for k, v in os.environ.items() if not k.startswith(("COMPOSE_", "IRMINSUL_"))}
    settings = dict(line.split("=", 1) for line in (ROOT / "deploy/env.development").read_text().splitlines()
                    if line and not line.startswith("#"))
    dev = Stack("development", project, ROOT, env | {
        "COMPOSE_FILE": "deploy/compose.yaml", "COMPOSE_PROJECT_NAME": project,
        "COMPOSE_PROFILES": "development", "COMPOSE_ENV_FILES": "deploy/env.development",
    })
    with TemporaryDirectory() as scratch, ExitStack() as cleanup:
        # A separate root lets us test default .env selection without touching
        # the developer's installation or writing a .env to the checkout.
        root = Path(scratch)
        (root / "deploy").mkdir()
        for name in ("compose.yaml", "init-db.sh"):
            shutil.copy2(ROOT / "deploy" / name, root / "deploy" / name)
        (root / "target").symlink_to(ROOT / "target", target_is_directory=True)
        rejects(dev)
        dev.preflight()
        cleanup.callback(shutil.rmtree, directory)
        cleanup.callback(dev.down)
        # Reject a missing credential and reusing one audience's value in another file.
        scoped = directory / "management"
        saved = directory / "displaced"
        scoped.rename(saved)
        try:
            dev.preflight(reject=True)
            shutil.copyfile(directory / "workload", scoped)
            dev.preflight(reject=True)
        finally:
            saved.replace(scoped)
        dev.boot(directory, build=True)
        boundaries(dev, directory)
        dev.compose("stop", "--timeout", "5", *sorted(SERVICES["full"] - {"postgres", "migrate"}))
        # Reclaim the test project's unused web bridges before creating
        # another complete installation in Docker's bounded address pool.
        command("docker", "network", "rm", *(f"{project}_{name}" for name in
                ("studio-edge", "portal-edge", "studio", "portal")))

        def role(mode):
            name = project + "-" + mode
            values = settings | {"SECRET_DIR": str(directory), "IRMINSUL_MODE": mode}
            if mode != "full":
                keep = {"SECRET_DIR", "IRMINSUL_MODE", "DB_HOST", "BOUNDARY"}
                if mode == "studio":
                    keep.update(["STUDIO_VERSION", "API_VERSION", "PUBLISHER_VERSION", "OIDC_ISSUER",
                                 "STUDIO_ORIGIN", "MANAGEMENT_URL", "AGENT_URL"])
                elif mode == "portal":
                    keep.update(["PORTAL_VERSION", "API_VERSION", "OIDC_ISSUER", "PORTAL_ORIGIN", "AGENT_URL"])
                else:
                    keep.update(["RUNTIME_VERSION", "LLM_URL", "MCP_URL"])
                values = {k:v for k,v in values.items() if k in keep}
            content = "".join(f"{k}={v}\n" for k,v in values.items())
            path = ".env." + mode
            (root / path).write_text(content)
            explicit = Stack(mode, name, root, env,
                             ["--env-file", path, "-f", "deploy/compose.yaml", "-p", name, "--profile", mode])
            explicit.preflight()
            if mode == "full":
                template = dict(line.split("=", 1) for line in (ROOT / "deploy/env.example").read_text().splitlines()
                                if line and not line.startswith("#"))
                assert template["COMPOSE_FILE"] == "deploy/compose.yaml" and template["COMPOSE_PROFILES"] == "full"
                assert template["IRMINSUL_MODE"] == "full" and template["BOUNDARY"] == "external"
                template.update(values, COMPOSE_PROJECT_NAME=name)
                (root / ".env").write_text("".join(f"{k}={v}\n" for k, v in template.items()))
                default = Stack(mode, name, root, env)
                default.preflight()
                model = json.loads(default.compose("config", "--format", "json"))
                assert model == json.loads(explicit.compose("config", "--format", "json"))
                assert model["volumes"]["data"]["name"] != json.loads(
                    dev.compose("config", "--format", "json"))["volumes"]["data"]["name"]
                return default, explicit
            return explicit, None

        def attach(stack, group, database=None):
            group.callback(stack.down)
            stack.compose("create", "--no-build")
            peers = {
                "studio": {"postgres": ["studio-db", "publisher-db"], "test-idp": ["studio-auth", "login"],
                           "mock-gateway": ["management"]},
                "portal": {"postgres": ["portal-db"], "test-idp": ["portal-auth"], "mock-gateway": ["agent"]},
                "runtime": {"postgres": ["runtime-db"], "mock-gateway": ["workload"]},
            }
            for mode in (peers if stack.mode == "full" else [stack.mode]):
                for service, networks in peers[mode].items():
                    if service == "postgres" and not database:
                        continue
                    for network in networks:
                        stack.peer(group, network, dev, service)

        with ExitStack() as combined:
            full, explicit = role("full")
            attach(full, combined)
            full.boot(directory)
            full.stop_web()
            explicit.boot(directory)
            print("Default and explicit full resolved identically and both started", flush=True)

        # Only the migrated database and the two independent fixture peers
        # remain. Each split installation gets its own private networks.
        def independent(mode, group):
            stack, _ = role(mode)
            attach(stack, group, database=True)
            issuer = dev.compose("ps", "-q", "test-idp") if mode == "portal" else None
            stack.boot(directory, issuer=issuer)
            return stack

        def only_peers():
            assert set(dev.compose("ps", "--services", "--status", "running").splitlines()) == {
                "test-idp", "mock-gateway", "postgres"}

        with ExitStack() as authoring:
            only_peers()
            studio = independent("studio", authoring)
            draft(directory, studio.sessions["studio"])
            skill_import(directory, studio.sessions["studio"])
            assert sql(dev, "SELECT count(*) FROM irminsul.skill_candidates") == "1"
            assert sql(dev, "SELECT count(*) FROM irminsul.drafts") == "1"
            print("Studio saved an Agent draft and a 128 KiB Skill without a runtime or Portal", flush=True)
        with ExitStack() as split:
            only_peers()
            independent("runtime", split)
            result = client("container:" + dev.compose("ps", "-q", "mock-gateway"), "task",
                            mounts=("--mount", f"type=bind,src={directory}/agent,dst=/run/secrets/agent,ro"))
            assert result == "Signed gateway task completed without Studio or Portal"
            print(result, flush=True)
            portal = independent("portal", split)
            portal_task(directory, portal.sessions["portal"])
            assert sql(dev, "SELECT count(*) FROM irminsul.runs WHERE state='completed'") == "2"
            print("Portal submitted and read the authorized result without Studio", flush=True)
        print("V24 and V25 passed", flush=True)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("assertions required")
    if sys.argv[1:2] == ["wait"]:
        def selected(*args):
            return command("docker", "compose", *sys.argv[2:], *args)
        services = set(selected("config", "--services").splitlines())
        ready(selected, next(name for name, expected in SERVICES.items() if expected == services))
    else:
        exercise()
