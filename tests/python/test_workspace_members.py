"""Offline unit tests for scripts/workspace_members.py."""
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
import subprocess
import sys
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/workspace_members.py"


def load_module():
    spec = spec_from_file_location("workspace_members", SCRIPT)
    assert spec is not None and spec.loader is not None
    mod = module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class WorkspaceMembersTest(unittest.TestCase):
    def test_topological_order_respects_internal_dependencies_and_skips_unpublishable(self):
        mod = load_module()
        meta = {
            "workspace_root": "/repo",
            "packages": [
                {
                    "name": "ahi",
                    "version": "0.38.0",
                    "manifest_path": "/repo/Cargo.toml",
                    "dependencies": [{"name": "ahi-tools-ip", "kind": None}],
                },
                {
                    "name": "ahi-tools-ip",
                    "version": "0.1.0",
                    "manifest_path": "/repo/crates/ahi-tools-ip/Cargo.toml",
                    "dependencies": [{"name": "ahi-ip", "kind": None}],
                },
                {
                    "name": "ahi-ip",
                    "version": "0.1.0",
                    "manifest_path": "/repo/crates/ahi-ip/Cargo.toml",
                    "dependencies": [{"name": "ahi-tools-hdl", "kind": None}],
                },
                {
                    "name": "ahi-tools-hdl",
                    "version": "0.1.0",
                    "manifest_path": "/repo/crates/ahi-tools-hdl/Cargo.toml",
                    "dependencies": [],
                },
                {
                    "name": "ahi-internal-only",
                    "version": "0.1.0",
                    "publish": [],
                    "manifest_path": "/repo/crates/ahi-internal-only/Cargo.toml",
                    "dependencies": [],
                },
            ],
        }
        ordered = [m["name"] for m in mod.topological_members(meta)]
        self.assertEqual(ordered, ["ahi-tools-hdl", "ahi-ip", "ahi-tools-ip"])

    def test_detects_member_cycle(self):
        mod = load_module()
        meta = {
            "workspace_root": "/repo",
            "packages": [
                {
                    "name": "a",
                    "version": "0.1.0",
                    "manifest_path": "/repo/crates/a/Cargo.toml",
                    "dependencies": [{"name": "b", "kind": None}],
                },
                {
                    "name": "b",
                    "version": "0.1.0",
                    "manifest_path": "/repo/crates/b/Cargo.toml",
                    "dependencies": [{"name": "a", "kind": None}],
                },
            ],
        }
        with self.assertRaises(ValueError):
            mod.topological_members(meta)

    def test_cli_reports_real_workspace_in_valid_dependency_order(self):
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--format", "tsv"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            check=True,
        )
        rows = [line.split("\t") for line in proc.stdout.splitlines() if line.strip()]
        names = [r[0] for r in rows]
        self.assertIn("ahi-policy", names)
        self.assertIn("ahi-agent", names)
        self.assertIn("ahi-tools-hdl", names)
        self.assertIn("ahi-ip", names)
        self.assertIn("ahi-tools-ip", names)
        self.assertLess(names.index("ahi-policy"), names.index("ahi-agent"))
        self.assertLess(names.index("ahi-tools-hdl"), names.index("ahi-ip"))
        self.assertLess(names.index("ahi-ip"), names.index("ahi-tools-ip"))


if __name__ == "__main__":
    unittest.main()
