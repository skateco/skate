#!/usr/bin/env python3
"""Exercise the standalone converter with a read-only fake legacy CLI."""

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
EXPECTED = HERE.parent / "testdata" / "namespace-migration.yaml"
CONFIG = """current-context: development
clusters:
- name: first
  policy:
    first-only: {}
  nodes: []
- name: development
  policy:
    development-only: {}
  nodes: []
- name: production
  default-user: skate-deploy
  default-key: /private/deploy-key
  admin-key: /private/admin-key
  deploy_keys:
  - id: ci
    public_key: ssh-ed25519 test-key
  nodes:
  - name: node-1
    key: /private/node-key
    host_key: staging-host-key
  policy:
    monitoring:
      hostPath:
      - prefix: /proc
        readOnly: true
      hostPID: true
"""
FAKE_SKATE = """#!/usr/bin/env python3
import json
import os
import sys

kind = sys.argv[2]
assert sys.argv[1:] == [
    "get", kind, "-A", "-o", "json", "--skateconfig", os.environ["TEST_CONFIG"],
    "--context", "production",
] + (["--neat"] if kind == "all" else [])
with open(os.environ["TEST_COMMANDS"], "a") as out:
    print(kind, file=out)
if os.environ.get("TEST_PARTIAL"):
    # Older CLI versions may print an error while still exiting successfully.
    print("node-2: connection timed out", file=sys.stderr)
if os.environ.get("TEST_STALE"):
    print("WARNING: config.web: resource on node-2 has generation 3 when latest is 5", file=sys.stderr)
if os.environ.get("TEST_MALFORMED"):
    print("{invalid")
    sys.exit(0)
items = {
    "all": [
        {"kind": "Secret", "metadata": {"namespace": "web"}, "data": {"k": "should-not-export"}},
        {"kind": "DaemonSet", "metadata": {"namespace": "monitoring"}},
        {"kind": "IngressClass", "metadata": {"name": "external"}},
        {"kind": "Deployment", "metadata": {"namespace": "skate"}},
    ],
    "pod": [
        {"kind": "Pod", "metadata": {"namespace": "runtime-only"}},
        {"kind": "Pod", "metadata": {"namespace": "web"}},
    ],
    "pvc": [{"kind": "PersistentVolumeClaim", "metadata": {"namespace": "implicit-only"}}],
}
print(json.dumps({"apiVersion": "v1", "kind": "List", "items": items[kind]}))
"""


class MigratePolicyTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.config = root / "config.yaml"
        self.config.write_text(CONFIG)
        self.commands = root / "commands"
        fake = root / "skate"
        fake.write_text(FAKE_SKATE)
        fake.chmod(0o700)
        self.env = {
            **os.environ,
            "PATH": f"{root}{os.pathsep}{os.environ['PATH']}",
            "TEST_CONFIG": str(self.config),
            "TEST_COMMANDS": str(self.commands),
        }

    def convert(self, *args, **env):
        return subprocess.run(
            [sys.executable, HERE / "migrate-access-policy.py", "--skateconfig", self.config, *args],
            env={**self.env, **env},
            capture_output=True,
            text=True,
        )

    def test_discovers_workloads_merges_explicit_names_and_excludes_credentials(self):
        result = self.convert("--context", "production", "--discover",
                              "--namespace", "empty", "--namespace", "web",
                              "--namespace", "empty", "--namespace", "monitoring")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.commands.read_text().splitlines(), ["all", "pod", "pvc"])
        self.assertEqual(result.stdout, EXPECTED.read_text())
        for unexpected in ("private", "test-key", "staging-host-key", "should-not-export"):
            self.assertNotIn(unexpected, result.stdout)
        self.assertEqual(self.config.read_text(), CONFIG)

    def test_stale_copies_on_other_nodes_do_not_stop_discovery(self):
        result = self.convert("--context", "production", "--discover",
                              "--namespace", "empty", "--namespace", "web",
                              "--namespace", "empty", "--namespace", "monitoring",
                              TEST_STALE="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, EXPECTED.read_text())
        self.assertIn("has generation 3 when latest is 5", result.stderr)

    def test_current_context_then_first_and_explicit_policy_only_without_network(self):
        result = self.convert()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("name: development-only", result.stdout)

        result = self.convert("--context", "production")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("name: monitoring", result.stdout)
        self.assertNotIn("name: web", result.stdout)

        self.config.write_text(CONFIG.replace("current-context: development\n", ""))
        result = self.convert()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("name: first-only", result.stdout)
        self.assertFalse(self.commands.exists())

    def test_invalid_missing_context_and_partial_discovery_produce_no_output(self):
        for args, env, message in (
            (["--context", "missing"], {}, "expected exactly one cluster"),
            (["--namespace", "Bad.Name"], {}, "reserved or invalid namespace"),
            (["--context", "production", "--discover"], {"TEST_PARTIAL": "1"}, "possibly incomplete"),
            (["--context", "production", "--discover"], {"TEST_MALFORMED": "1"}, "Expecting property"),
        ):
            with self.subTest(args=args, env=env):
                result = self.convert(*args, **env)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")
                self.assertIn(message, result.stderr)

    def test_duplicate_keys_and_invalid_policy_produce_no_output(self):
        for invalid, message in (
            (CONFIG.replace("      hostPID: true", "      hostPID: true\n      hostPID: false"),
             "invalid or duplicate YAML"),
            (CONFIG.replace("    monitoring:", "    defaults:"), "defaults is reserved"),
            (CONFIG + "    invalid: true\n", "expected a grant map"),
        ):
            with self.subTest(message=message):
                self.config.write_text(invalid)
                result = self.convert("--context", "production")
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")
                self.assertIn(message, result.stderr)


if __name__ == "__main__":
    unittest.main()
