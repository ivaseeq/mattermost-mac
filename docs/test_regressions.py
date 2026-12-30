"""Lightweight tests for the registry and candidate receipt validator."""

import copy
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from validate_regressions import (
    REGISTRY, ROOT, TARGET, candidate_git, check_receipt, load_registry, unique_object,
)


class RegressionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.cases = load_registry()
        cls.revision = candidate_git("rev-parse", "HEAD").strip()
        cls.package = "a" * 64
        cls.digest = hashlib.sha256(REGISTRY.read_bytes()).hexdigest()

    def setUp(self):
        def entry(by):
            return {
                "status": "pass", "by": by,
                "evidence": "synthetic-receipt", "revision": self.revision,
            }

        self.receipt = {
            "revision": self.revision, "target": TARGET,
            "package_sha256": self.package, "registry_sha256": self.digest,
            "runs": {
                key: (dict(entry("runner"), package_sha256=self.package)
                      if case["mode"] == "package" else entry("runner"))
                for key, case in self.cases.items()
            },
            "review": dict(entry("reviewer"), package_sha256=self.package),
        }

    def check(self, receipt):
        check_receipt(receipt, self.cases, self.revision, self.package, self.digest)

    def test_registered_issue_links_and_exact_selector(self):
        self.assertEqual(self.cases["outbox-damaged-record"]["mode"], "test")
        self.assertIn("/issues/773", self.cases["draft-after-close"]["origins"])

    def test_registry_rejects_duplicate_ids_and_broken_references(self):
        source = REGISTRY.read_text(encoding="utf-8")
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / REGISTRY.name
            for content, message in (
                (source + source.splitlines()[1] + "\n", "duplicate ID"),
                (source.replace("#followed-threads", "#missing-heading"), "unknown heading"),
                (source.replace("F04.catch-up", "F04.missing-action"), "unknown or duplicate action"),
                (source.replace("\texternal-analogue\t", "\tclosed-upstream\t"), "invalid Postroom status"),
            ):
                with self.subTest(message=message), patch("validate_regressions.REGISTRY", path):
                    path.write_text(content, encoding="utf-8")
                    with self.assertRaisesRegex(ValueError, message):
                        load_registry()

    def test_candidate_cli_passes_matching_receipt(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "results.json"
            path.write_text(json.dumps(self.receipt), encoding="utf-8")
            cmd = [
                sys.executable, "-B", str(REGISTRY.with_name("validate_regressions.py")),
                "--candidate", self.revision, "--package-sha256", self.package,
                "--results", str(path),
            ]
            result = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            path.write_text(json.dumps(dict(self.receipt, revision="b" * 40)), encoding="utf-8")
            result = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("another revision", result.stderr)

    def test_missing_and_unknown_runs(self):
        with self.assertRaisesRegex(ValueError, "missing runs"):
            self.check(dict(self.receipt, runs={}))
        self.receipt["runs"]["unknown"] = {}
        with self.assertRaisesRegex(ValueError, "unknown runs"):
            self.check(self.receipt)

    def test_nonpassing_and_stale_runs(self):
        key = "draft-after-close"
        for field, value, message in (
            ("status", "skipped", "stable pass"),
            ("status", "partial", "stable pass"),
            ("status", "flaky", "stable pass"),
            ("revision", "b" * 40, "stale run"),
            ("package_sha256", "b" * 64, "wrong package"),
            ("evidence", "", "missing evidence"),
        ):
            with self.subTest(field=field, value=value):
                changed = copy.deepcopy(self.receipt)
                changed["runs"][key][field] = value
                with self.assertRaisesRegex(ValueError, message):
                    self.check(changed)

    def test_review_and_registry_are_required(self):
        for field, value, message in (
            ("by", "RUNNER", "independent"),
            ("status", "partial", "stable pass"),
            ("revision", "b" * 40, "stale revision"),
            ("package_sha256", "b" * 64, "wrong package"),
        ):
            with self.subTest(field=field):
                changed = copy.deepcopy(self.receipt)
                changed["review"][field] = value
                with self.assertRaisesRegex(ValueError, message):
                    self.check(changed)
        with self.assertRaisesRegex(ValueError, "another registry"):
            self.check(dict(self.receipt, registry_sha256="b" * 64))
        changed = dict(self.receipt)
        del changed["review"]
        with self.assertRaisesRegex(ValueError, "unexpected fields"):
            self.check(changed)

    def test_duplicate_keys_cannot_replace_failed_evidence(self):
        with self.assertRaisesRegex(ValueError, "duplicate receipt field status"):
            json.loads('{"status":"failed","status":"pass"}', object_pairs_hook=unique_object)


if __name__ == "__main__":
    unittest.main()
