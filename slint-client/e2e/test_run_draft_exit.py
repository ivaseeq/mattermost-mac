import contextlib
import io
import json
import plistlib
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import run_draft_exit as runner


class DraftExitRunnerTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.record = self.root / "invocations"
        self.refusal = self.root / "refuse-second-preflight"
        self.app = self.root / "Synthetic.app"
        executable = self.app / "Contents" / "MacOS" / "synthetic"
        executable.parent.mkdir(parents=True)
        executable.write_bytes(b"synthetic executable")
        executable.chmod(0o700)
        (self.app / "Contents" / "Info.plist").write_bytes(plistlib.dumps({
            "CFBundleIdentifier": "io.github.ivaseeq.postroom",
            "CFBundleExecutable": executable.name,
        }))
        self.driver = self.root / "stub-driver"
        self.driver.write_text(f"#!{sys.executable}\n" + f"""
import json
import os
import sys
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

record = Path({str(self.record)!r})
with record.open("a") as out:
    print("preflight" if len(sys.argv) == 2 else os.environ["MM_TEST_DRAFT_EXIT"], file=out)
if sys.argv[1:] == ["--draft-exit-preflight"]:
    assert os.environ["MM_TEST_DRAFT_EXIT_UID"] == "123"
    assert os.environ["HOME"] == os.environ["MM_TEST_DRAFT_EXIT_HOME"]
    assert "MM_TEST_TOKEN_A" not in os.environ
    proof = dict.fromkeys({runner.PREFLIGHT_CHECKS!r}, True)
    if Path({str(self.refusal)!r}).exists() and len(record.read_text().splitlines()) > 1:
        proof["graphicsSessionMatchesConsole"] = False
    print(json.dumps(proof))
    sys.exit(0)

assert len(sys.argv) == 4
relay, peer = os.environ["MM_TEST_URL"], os.environ["MM_TEST_PEER_URL"]
try:
    urlopen(Request(relay + "/api/v4/posts", method="POST"), timeout=5)
except HTTPError as error:
    assert error.code == 401
else:
    raise AssertionError("canary was accepted")
body = json.dumps({{"channel_id": os.environ["MM_TEST_CHANNEL"],
                    "message": "Synthetic draft-exit readback control"}}).encode()
with urlopen(Request(peer + "/api/v4/posts", data=body, headers={{
    "Authorization": "Bearer " + os.environ["MM_TEST_TOKEN_B"],
    "Content-Type": "application/json",
}}), timeout=5) as response:
    assert response.status == 201
delayed = os.environ.get("MM_TEST_DRAFT_EXIT_DELAY_CONTROL") == "1"
private = os.environ["MM_TEST_TOKEN_A"] + os.environ["HOME"]
print(private, file=sys.stderr)
print(json.dumps({{
    "scenario": os.environ["MM_TEST_DRAFT_EXIT"],
    "executableSHA256": {runner.sha256(executable)!r},
    "oldPID": 41, "newPID": 42, "peerCheckedChannels": 3,
    "finalEditToExitActionMs": 230 if delayed else 18,
    "finalEditToObservedProcessExitMs": 250 if delayed else 32,
    "baselineStillOnDiskBeforeExitAction": not delayed,
    "quickExitConfirmed": not delayed, "delayedQuitControl": delayed,
    "relayRejectedPostControlAttempts": 1, "clientMessagePostAttempts": 0, "peerNewPosts": 0,
    "exactDraftOnDiskAfterExit": True, "exactDraftRestored": True, "thirdChannelControlDetected": True,
    "private": private, "screenshot": sys.argv[3],
}}))
""", encoding="utf-8")
        self.driver.chmod(0o700)
        self.args = SimpleNamespace(
            app=self.app, driver=self.driver, relay=Path(__file__).with_name("loopback_gate.py"),
            confirmed_uid=123, confirmed_home=self.root / "private-home",
            expected_driver_sha256=runner.sha256(self.driver),
            expected_executable_sha256=runner.sha256(executable),
            summary=self.root / "evidence.jsonl", delayed_control=False,
        )

    def run_with_stub(self):
        logs = io.StringIO()
        with patch.object(runner, "verify_console"), contextlib.redirect_stdout(logs):
            runner.run(self.args)
        self.assertNotIn(str(self.root), logs.getvalue())

    def read_evidence(self):
        self.assertEqual(stat.S_IMODE(self.args.summary.stat().st_mode), 0o600)
        content = self.args.summary.read_text()
        self.assertNotIn("private", content)
        self.assertNotIn("screenshot", content)
        self.assertNotIn(str(self.root), content)
        return [json.loads(line) for line in content.splitlines()]

    def test_driver_digest_stops_before_preflight(self):
        self.args.expected_driver_sha256 = "0" * 64
        with self.assertRaisesRegex(runner.RunFailed, "driver digest"):
            self.run_with_stub()
        self.assertFalse(self.record.exists())
        self.assertFalse(self.args.summary.exists())

    def test_suite_and_separate_delayed_control(self):
        self.run_with_stub()
        rows = self.read_evidence()
        self.assertEqual([row["scenario"] for row in rows], list(runner.MODES))
        for row in rows:
            self.assertIs(row["quickExitConfirmed"], True)
            self.assertEqual((row["oldPID"], row["newPID"]), (41, 42))
            self.assertEqual(row["driverSHA256"], self.args.expected_driver_sha256)
            self.assertEqual(row["upstreamClientMessagePostAttempts"], 0)
        self.args.delayed_control = True
        self.args.summary = self.root / "delayed.jsonl"
        self.run_with_stub()
        delayed, = self.read_evidence()
        self.assertEqual(delayed["scenario"], "quit-channel")
        self.assertIs(delayed["quickExitConfirmed"], False)
        self.assertEqual(delayed["finalEditToExitActionMs"], 230)
        self.assertEqual(self.record.read_text().splitlines(),
                         [event for mode in (*runner.MODES, "quit-channel") for event in ("preflight", mode)])

    def test_quartz_refusal_stops_remaining_cases(self):
        self.refusal.touch()
        with self.assertRaisesRegex(runner.RunFailed, "Quartz"):
            self.run_with_stub()
        self.assertEqual(self.record.read_text().splitlines(), ["preflight", "quit-channel", "preflight"])
        self.assertEqual([row["scenario"] for row in self.read_evidence()], ["quit-channel"])
