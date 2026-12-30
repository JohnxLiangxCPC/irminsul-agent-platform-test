"""V24. Start real containers using private credentials and fixture peers only."""
from contextlib import ExitStack
from http.client import HTTPSConnection
from pathlib import Path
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


def command(*args, cwd=ROOT, env=None, reject=False):
    p = subprocess.run(args, cwd=cwd, env=env, capture_output=True, text=True, timeout=200)
    if reject:
        assert p.returncode != 0 and "Preflight refused" in p.stderr, "bad configuration accepted"
    elif p.returncode:
        # The resolved configuration, Docker metadata and OIDC flow are private.
        raise RuntimeError(f"{Path(args[0]).name} {args[1]} failed, exit {p.returncode}")
    return p.stdout.strip()


def request(site, directory, path, headers=None, expected=200):
    port = PORTS.get(site, 8310)
    ca = directory / ("portal.crt" if site == "portal" else "studio.crt")
    conn = HTTPSConnection(site + ".localhost", port, context=ssl.create_default_context(cafile=ca), timeout=8)
    # Pin the socket to loopback but still verify the certificate and Host.
    conn._create_connection = lambda *args, **kw: socket.create_connection(("127.0.0.1", port), timeout=8)
    try:
        conn.request("GET", path, headers=headers or {})
        response = conn.getresponse()
        body = response.read()
        assert response.status == expected, f"{site} expected HTTP {expected}, got {response.status}"
        return response.headers, body
    finally:
        conn.close()


def website(site, directory, authorize=True):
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
    if not authorize:
        return
    reply = request("idp", directory, "/authorize?" + target.query, expected=303)[0]
    callback = urlsplit(reply["location"])
    assert callback.netloc == f"{site}.localhost:{PORTS[site]}" and callback.path == "/auth/callback"
    cookie = start["set-cookie"].split(";")[0]
    signed = get("/auth/callback?" + callback.query, headers={"cookie": cookie}, expected=303)[0]
    session = next(c.split(";")[0] for c in signed.get_all("set-cookie")
                   if c.startswith("__Host-irminsul-" + site + "="))
    me = json.loads(get(prefix + "me", headers={"cookie": session})[1])
    assert me["workspace"] == "review" and me["displayName"] == site.title() + " tester"
    if site == "portal":
        headers = {"cookie": session, "x-csrf-token": me["csrfToken"], "origin": "https://portal.localhost:8321"}
        catalog = json.loads(get(prefix + "agents", headers=headers)[1])
        assert catalog["agents"][0]["id"] == "pr-summarizer"


def ready(compose, mode, timeout=95):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        ids = compose("ps", "--all", "--quiet").splitlines()
        assert len(ids) == len(SERVICES[mode]), "unexpected container count"
        info = json.loads(command("docker", "inspect", *ids))
        statuses = {}
        for item in info:
            service = item["Config"]["Labels"]["com.docker.compose.service"]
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
        if set(statuses) == SERVICES[mode]:
            print(mode, " ".join(f"{s}={statuses[s]}" for s in sorted(statuses)), flush=True)
            return
        time.sleep(1)
    raise TimeoutError("not healthy: " + ", ".join(sorted(SERVICES[mode] - set(statuses))))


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

    def boot(self, directory, build=False):
        self.compose("up", "-d", *(["--build"] if build else []))
        if self.mode == "development":
            print(command("bash", ROOT / "tests/e2e/wait_ready.sh", env=self.env), flush=True)
        else:
            ready(self.compose, self.mode)
        for site in sorted(SERVICES[self.mode] & PORTS.keys()):
            website(site, directory, authorize=self.mode != "portal")
        if "agent-runtime" in SERVICES[self.mode]:
            runtime(self.compose)
        print(self.mode, "role checks passed", flush=True)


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
        override.write_text('services:\n  api:\n    ports: ["127.0.0.1:8380:8311"]\n')
        dev.preflight("-f", str(ROOT / "deploy/compose.yaml"), "-f", str(override), reject=True)
    print("Rejected wildcard, mixed profiles, live or missing settings, floating image and extra port", flush=True)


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
        dev.boot(directory, build=True)
        dev.stop_web()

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
            if database:
                stack.peer(group, "storage", database, "postgres")
            stack.peer(group, "upstream", dev, "mock-gateway")
            if stack.mode != "runtime":
                stack.peer(group, "upstream", dev, "test-idp")
            if stack.mode in ("full", "studio"):
                stack.peer(group, "login", dev, "test-idp")

        full, explicit = role("full")
        attach(full, cleanup)
        full.boot(directory)
        full.stop_web()
        explicit.boot(directory)
        print("Default and explicit full resolved identically and both started", flush=True)
        full.compose("stop", "--timeout", "5", "studio", "api", "publisher", "portal", "portal-api", "agent-runtime")
        for mode in ("studio", "portal", "runtime"):
            with ExitStack() as split:
                stack, _ = role(mode)
                attach(stack, split, full)
                stack.boot(directory)
        print("V24 passed", flush=True)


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
