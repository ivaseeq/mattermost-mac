"""Cacheless CLI contract tests for the target-specific notice pins."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("third-party-notices.py")
TARGETS = ("aarch64-apple-darwin", "x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc")


class NoticePins(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="postroom-notice-pins-")
        self.addCleanup(scratch.cleanup)
        self.base = Path(scratch.name)
        client = self.base / "fixture"
        (client / "scripts").mkdir(parents=True)
        self.script = Path(shutil.copyfile(SCRIPT, client / "scripts" / SCRIPT.name))
        (client / "licenses").mkdir()
        self.pin_file = client / "licenses/notices-sha256.json"
        self.payloads = {
            target: f"Synthetic notice for {target}\n".encode() for target in TARGETS
        }
        self.pins = {
            target: hashlib.sha256(payload).hexdigest()
            for target, payload in self.payloads.items()
        }
        self.write_pins()
        self.archive_dir = self.base / "already extracted"
        self.archive_dir.mkdir()
        self.notice = self.archive_dir / "THIRD-PARTY-NOTICES.txt"
        self.env = {
            **os.environ,
            "CARGO_HOME": str(self.base / "unprovisioned"),
            "PATH": str(self.base / "no-tools"),
            "LC_ALL": "C",
        }

    def write_pins(self):
        self.pin_file.write_text(json.dumps(self.pins), encoding="ascii")

    def check_notice(self, target):
        return subprocess.run(
            [sys.executable, str(self.script), "--target", target, "--check", self.notice.name],
            cwd=self.archive_dir, env=self.env, capture_output=True, text=True,
        )

    def test_all_targets_from_extracted_archive_without_cargo_or_lockfile(self):
        for target, payload in self.payloads.items():
            with self.subTest(target=target):
                self.notice.write_bytes(payload)
                result = self.check_notice(target)
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_tampering_and_cross_target_notice_are_rejected(self):
        target = TARGETS[0]
        for payload in (self.payloads[target] + b"tampered", self.payloads[TARGETS[1]]):
            with self.subTest(payload=payload):
                self.notice.write_bytes(payload)
                result = self.check_notice(target)
                self.assertEqual(result.returncode, 1)
                self.assertIn("packaged notices SHA-256 differs", result.stderr)

    def test_invalid_pin_is_rejected(self):
        target = TARGETS[0]
        self.notice.write_bytes(self.payloads[target])
        self.pins[target] = "unverified"
        self.write_pins()
        result = self.check_notice(target)
        self.assertEqual(result.returncode, 1)
        self.assertIn("invalid pinned notice SHA-256", result.stderr)


if __name__ == "__main__":
    unittest.main()
