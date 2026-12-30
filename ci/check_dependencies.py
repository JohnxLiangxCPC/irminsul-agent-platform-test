"""Check the locked Cargo graph before building any workspace code."""

import json
from pathlib import Path
import subprocess
import sys


ALLOWED_INTERNAL = {
    "contracts": set(),
    "definition": {"contracts"},
    "memory": {"contracts"},
    "executor": {"contracts", "definition"},
    "publication": {"contracts", "definition"},
    "skills": {"definition"},
    "workflow": {"contracts", "definition"},
}
ADAPTERS = {"celestia-client", "storage", "a2a"}


def violations(root, metadata):
    if Path(metadata["workspace_root"]).resolve() != root:
        yield "run this check at the workspace root"
        return

    for package in metadata["packages"]:
        name = package["name"]
        if package["source"] is not None:
            if name == "celestia" or name.startswith("celestia-"):
                yield f"{name}: external Celestia crate"
            continue

        # Includes path packages outside the member list and local registry patches.
        if not Path(package["manifest_path"]).resolve().is_relative_to(root):
            yield f"{name}: manifest outside workspace"

        for dep in package["dependencies"]:
            if "path" not in dep:
                continue
            # Cargo reports the original package name even for renamed dependencies.
            target = dep["name"]
            if not Path(dep["path"]).resolve().is_relative_to(root):
                yield f"{name} -> {target}: path dependency outside workspace"
            if (
                (name in ALLOWED_INTERNAL and target not in ALLOWED_INTERNAL[name])
                or (name in ADAPTERS and target in ADAPTERS)
                or (name == "api" and target == "agent-runtime")
            ):
                yield f"{name} -> {target}: forbidden internal dependency"


def main():
    result = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--all-features"],
        stdout=subprocess.PIPE,
    )
    if result.returncode:
        return result.returncode

    errors = sorted(set(violations(Path.cwd().resolve(), json.loads(result.stdout))))
    for error in errors:
        print(error, file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(main())
