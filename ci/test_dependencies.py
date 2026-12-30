"""Build valid offline Cargo fixtures and check the boundary command's exit status."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


CHECK = Path(__file__).resolve().with_name("check_dependencies.py")


def crate(directory, name, dependencies=""):
    (directory / "src").mkdir(parents=True)
    (directory / "src/lib.rs").write_text("")
    (directory / "Cargo.toml").write_text(
        f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n'
        + dependencies
    )


class Boundaries(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name) / "repo"

    def check(self, error=None):
        build = subprocess.run(
            ["cargo", "check", "--offline", "--all-features", "--quiet"],
            cwd=self.root, capture_output=True, text=True,
        )
        self.assertEqual(build.returncode, 0, build.stderr)
        result = subprocess.run(
            [sys.executable, str(CHECK)], cwd=self.root, capture_output=True, text=True,
            env={**os.environ, "CARGO_NET_OFFLINE": "true"},
        )
        self.assertEqual(result.returncode, 1 if error else 0, result.stderr)
        if error:
            self.assertIn(error, result.stderr)

    def test_internal(self):
        crate(self.root, "definition", '[dependencies]\ncontracts = { path = "contracts" }')
        crate(self.root / "contracts", "contracts")
        self.check()

    def test_skill_packages_cannot_access_storage(self):
        crate(self.root, "skills", '[dependencies]\nstorage = { path = "storage" }')
        crate(self.root / "storage", "storage")
        self.check("skills -> storage: forbidden internal dependency")

    def test_workflow_compiler_cannot_call_gateways(self):
        crate(self.root, "workflow", '[dependencies]\nwire = { package = "celestia-client", path = "client" }')
        crate(self.root / "client", "celestia-client")
        self.check("workflow -> celestia-client: forbidden internal dependency")

    def test_sibling_with_common_prefix(self):
        crate(self.root, "api", '[dependencies]\nshared = { path = "../repo-other" }')
        crate(self.root.parent / "repo-other", "shared")
        self.check("api -> shared: path dependency outside workspace")

    def test_symlink_escape(self):
        crate(self.root, "api", '[dev-dependencies]\nshared = { path = "link" }')
        outside = self.root.parent / "other"
        crate(outside, "shared")
        (self.root / "link").symlink_to(outside, target_is_directory=True)
        self.check("path dependency outside workspace")

    def test_transitive_optional(self):
        crate(self.root, "api", '[dependencies]\ninner = { path = "inner" }')
        crate(self.root / "inner", "inner",
              '[dependencies]\nshared = { path = "../../other", optional = true }')
        crate(self.root.parent / "other", "shared")
        self.check("inner -> shared: path dependency outside workspace")

    def test_external_patch(self):
        crate(
            self.root, "api",
            '[dependencies]\nshared = "0.1"\n'
            '[patch.crates-io]\nshared = { path = "../other" }',
        )
        crate(self.root.parent / "other", "shared")
        self.check("shared: manifest outside workspace")

    def test_adapter_to_adapter(self):
        crate(self.root, "storage", '[dependencies]\na2a = { path = "a2a" }')
        crate(self.root / "a2a", "a2a")
        self.check("storage -> a2a: forbidden internal dependency")

    def test_renamed_internal_build_dependency(self):
        crate(self.root, "contracts",
              '[build-dependencies]\nhelper = { package = "definition", path = "helper" }')
        crate(self.root / "helper", "definition")
        self.check("contracts -> definition: forbidden internal dependency")


if __name__ == "__main__":
    unittest.main(verbosity=2)
