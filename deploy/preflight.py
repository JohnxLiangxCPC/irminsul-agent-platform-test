"""Validate resolved Compose services without disclosing the merged environment."""
from pathlib import Path
import json
import re
import secrets
import subprocess
import sys
import tempfile
import uuid

ROOT = Path(__file__).resolve().parents[1]
STUDIO = {"api", "studio", "publisher"}
PORTAL = {"portal-api", "portal"}
RUNTIME = {"agent-runtime"}
FULL = STUDIO | PORTAL | RUNTIME | {"postgres", "migrate"}
MODES = {"studio": STUDIO, "portal": PORTAL, "runtime": RUNTIME, "full": FULL,
         "development": FULL | {"test-idp", "mock-gateway"}}
PORTS = {"studio": "8310", "portal": "8321"}
NETWORKS = {
    "studio": "studio-edge studio login",
    "api": "studio-db studio-auth studio",
    "publisher": "publisher-db management",
    "portal": "portal-edge portal",
    "portal-api": "portal-db portal-auth agent portal",
    "agent-runtime": "runtime-db workload",
    "postgres": "studio-db portal-db publisher-db runtime-db migration-db",
    "migrate": "migration-db",
    "mock-gateway": "agent management workload",
    "test-idp": "studio-auth portal-auth login",
}
CREDENTIALS = {
    "studio": "studio.crt studio.key",
    "api": "app.db:database oidc.pub",
    "publisher": "publisher.db:database management",
    "portal": "portal.crt portal.key",
    "portal-api": "portal.db:database oidc.pub agent",
    "agent-runtime": "runtime.db:database ingress version workload",
    "postgres": "postgres.db app.db portal.db publisher.db runtime.db migrator.db",
    "migrate": "migrator.db:database version",
    "mock-gateway": "agent management workload ingress version",
    "test-idp": "oidc.key",
}
FIXTURE = {
    "OIDC_ISSUER": "https://idp.localhost:8310",
    "AGENT_URL": "http://mock-gateway:8401",
    "LLM_URL": "http://mock-gateway:8402",
    "MCP_URL": "http://mock-gateway:8403",
    "MANAGEMENT_URL": "http://mock-gateway:8404",
    "DB_HOST": "postgres",
}
BINDINGS = {
    "api": ["OIDC_ISSUER", "AGENT_URL", "DB_HOST"],
    "portal-api": ["OIDC_ISSUER", "AGENT_URL", "DB_HOST"],
    "publisher": ["MANAGEMENT_URL", "DB_HOST"],
    "agent-runtime": ["LLM_URL", "MCP_URL", "DB_HOST"],
    "migrate": ["DB_HOST"],
}


def require(ok, message):
    if not ok:
        raise SystemExit("Preflight refused: " + message)


def credentials(directory):
    # File-backed Compose secrets preserve host ownership. The parent is
    # private and each unprivileged container sees only its own file mounts.
    directory.parent.mkdir(mode=0o700, exist_ok=True)
    require(not directory.parent.is_symlink(), "unsafe credential parent")
    if directory.exists():
        return
    with tempfile.TemporaryDirectory(dir=directory.parent) as scratch:
        root = Path(scratch)
        for name in ("postgres.db", "app.db", "publisher.db", "runtime.db",
                     "migrator.db", "portal.db", "agent", "management", "workload", "ingress"):
            (root / name).write_text(secrets.token_hex(32))
        (root / "version").write_text(str(uuid.uuid4()))
        for site in ("studio", "portal"):
            names = f"DNS:{site}.localhost" + (",DNS:idp.localhost" if site == "studio" else "")
            subprocess.run(["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt",
                            "ec_paramgen_curve:P-256", "-nodes", "-days", "7",
                            "-subj", f"/CN={site}.localhost", "-addext", "subjectAltName=" + names,
                            "-keyout", str(root / f"{site}.key"), "-out", str(root / f"{site}.crt")],
                           check=True, capture_output=True)
        subprocess.run(["node", "--input-type=module", "-e", """
            import { generateKeyPairSync } from "node:crypto";
            import { writeFileSync } from "node:fs";
            const {privateKey, publicKey} = generateKeyPairSync("ed25519");
            writeFileSync("oidc.key", privateKey.export({format:"pem", type:"pkcs8"}));
            writeFileSync("oidc.pub", publicKey.export({format:"jwk"}).x);
        """], cwd=root, check=True, capture_output=True)
        for path in root.iterdir():
            path.chmod(0o444)
        root.rename(directory)


def config(*args):
    proc = subprocess.run(["docker", "compose", *sys.argv[1:], "config", *args],
                          text=True, capture_output=True, timeout=30)
    require(proc.returncode == 0, "cannot resolve Compose configuration")
    return proc.stdout


def boundaries(name, service):
    require(set(service["networks"]) == set(NETWORKS[name].split()), "unexpected service network")
    expected = []
    for secret in CREDENTIALS[name].split():
        source, _, target = secret.partition(":")
        expected.append((source, target or source))
    actual = [(s["source"], s.get("target", s["source"]).removeprefix("/run/secrets/")) for s in service.get("secrets", [])]
    require(sorted(actual) == sorted(expected), "unexpected credential mount")
    require(not any(service.get(k) for k in ("privileged", "cap_add", "devices", "configs", "volumes_from",
            "extra_hosts", "links", "external_links", "dns", "pid", "ipc")), "unsafe service override")
    if name == "postgres":
        mounts = service.get("volumes", [])
        require(len(mounts) == 2 and any(v["type"] == "volume" and v["source"] == "data" and
                v["target"] == "/var/lib/postgresql/data" for v in mounts) and
                any(v["type"] == "bind" and v.get("read_only") and Path(v["source"]).name == "init-db.sh" and
                v["target"] == "/docker-entrypoint-initdb.d/10-irminsul.sh" for v in mounts),
                "unexpected storage mount")
    else:
        require(not service.get("volumes") and service.get("read_only") and service.get("cap_drop") == ["ALL"],
                "unsafe application mount or capabilities")
    allowed = {"BOUNDARY", "IRMINSUL_MODE", "OTEL_TRACES_EXPORTER",
               "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
               "http_proxy", "https_proxy", "all_proxy", "no_proxy", *BINDINGS.get(name, [])}
    if name in ("api", "portal-api"):
        allowed.add("SITE_ORIGIN")
    if name == "postgres":
        allowed.update(["POSTGRES_DB", "POSTGRES_USER", "POSTGRES_PASSWORD_FILE"])
    require(service["environment"].keys() <= allowed and
            all(not v for k,v in service["environment"].items() if k.lower() in
                ("http_proxy", "https_proxy", "all_proxy")), "unexpected environment or proxy")


def main():
    options = sys.argv[1:]
    selected = []
    for i, arg in enumerate(options):
        if arg == "--profile":
            require(i+1 < len(options), "profile name required")
            selected.append(options[i+1])
        elif arg.startswith("--profile="):
            selected.append(arg.split("=", 1)[1])
    env = dict(line.split("=", 1) for line in config("--environment").splitlines() if "=" in line)
    if env.get("COMPOSE_PROFILES"):
        selected.extend(env["COMPOSE_PROFILES"].split(","))
    require(len(selected) == 1 and selected[0] in MODES, "select exactly one named profile")
    mode = selected[0]
    require(env.get("IRMINSUL_MODE") == mode, "mode does not match the profile")
    model = json.loads(config("--format", "json"))
    names = MODES[mode]
    require(set(config("--services").splitlines()) == set(model["services"]) == names,
            "unexpected service set")
    require(env.get("BOUNDARY") == "fixture", "external adapters await compatibility verification")
    require(not any(k.startswith("IRMINSUL_TEST_") or k in ("DATABASE_URL","CELESTIA_API_KEY",
                "OPENAI_API_KEY","ANTHROPIC_API_KEY") for k,v in env.items() if v),
            "use a clean fixture environment")
    for name, service in model["services"].items():
        boundaries(name, service)
        values = service.get("environment", {})
        require(values.get("BOUNDARY") == "fixture" and values.get("IRMINSUL_MODE") == mode,
                "installation mismatch")
        for key in BINDINGS.get(name, []):
            require(values.get(key) == FIXTURE[key], f"missing or mixed {name} destination")
        if name in ("api", "portal-api"):
            site = "studio" if name == "api" else "portal"
            require(values.get("SITE_ORIGIN") == f"https://{site}.localhost:{PORTS[site]}",
                    "unexpected site registration")
        if name != "postgres":
            image = "api" if name in ("migrate", "portal-api") else name
            require(re.fullmatch(r"irminsul/" + image + r":(?!latest$|unset$)[a-z0-9][a-z0-9._-]{0,127}",
                                 service.get("image", "")), "missing or floating service version")
        ports = service.get("ports", [])
        require(not service.get("network_mode") and len(ports) == int(name in PORTS),
                "unexpected host exposure")
        for port in ports:
            require((port.get("host_ip"), port.get("published"), port.get("target"), port.get("protocol"))
                    == ("127.0.0.1", PORTS[name], 8443, "tcp"), "incorrect web listener")
    for name, network in model["networks"].items():
        require(network["name"] == model["name"] + "_" + name and not network.get("external") and
                network.get("driver", "bridge") == "bridge", "unexpected shared network")
        if name in ("studio-edge", "portal-edge"):
            require(network["driver_opts"] == {"com.docker.network.bridge.enable_ip_masquerade": "false"},
                    "unexpected ingress network")
        else:
            require(network.get("internal") and not network.get("driver_opts"), "private network required")
    if "postgres" in names:
        volume = model["volumes"]["data"]
        require(volume["name"] == f"{model['name']}_{mode}_data" and
                not volume.get("external") and not volume.get("driver_opts") and
                volume.get("driver", "local") == "local", "unexpected installation volume")
    if mode == "development":
        directory = ROOT / ".deploy" / model["name"]
        require(all(Path(item["file"]).parent == directory for item in model["secrets"].values()),
                "development secrets must be project-local")
        credentials(directory)
    seen = set()
    for name, item in model["secrets"].items():
        path = Path(item["file"])
        require(path.name == name, "credential name mismatch")
        require(not path.is_symlink() and path.is_file() and 32 <= path.stat().st_size <= 16384 and
                not path.parent.is_symlink() and not path.parent.stat().st_mode & 0o077,
                "missing or unsafe secret file")
        value = path.read_bytes().strip()
        require(len(value) >= 32 and value not in seen, "invalid or reused credential")
        seen.add(value)
    print(f"{mode} ({len(names)}) " + " ".join(sorted(names)))


if __name__ == "__main__":
    try:
        main()
    except (OSError, KeyError, ValueError, subprocess.SubprocessError):
        raise SystemExit("Preflight refused: configuration or credential provisioning failed") from None
