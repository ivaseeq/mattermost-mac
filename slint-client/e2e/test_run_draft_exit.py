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
        self.refusal = self.root / "refuse-preflight"
        self.close_timeout = self.root / "close-timeout"
        self.timing_failure = self.root / "timing-failure"
        self.extra_post = self.root / "extra-post"
        self.process_evidence_override = self.root / "process-evidence-override"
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
    if Path({str(self.refusal)!r}).exists():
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
if Path({str(self.extra_post)!r}).exists():
    request = Request(peer + "/api/v4/posts", data=body, headers={{
        "Authorization": "Bearer " + os.environ["MM_TEST_TOKEN_A"],
    }})
    try:
        urlopen(request, timeout=5)
    except HTTPError as error:
        assert error.code == 403
    else:
        raise AssertionError("extra POST was accepted")
delayed = os.environ.get("MM_TEST_DRAFT_EXIT_DELAY_CONTROL") == "1"
private = os.environ["MM_TEST_TOKEN_A"] + os.environ["HOME"]
print(private, file=sys.stderr)
digest = {runner.sha256(executable)!r}
assert os.environ["MM_TEST_DRAFT_EXIT_EXECUTABLE_SHA256"] == digest
process = {{"executableSHA256": digest, "oldPID": 41}}
close_timeout = Path({str(self.close_timeout)!r}).exists()
if not close_timeout:
    process.update(newExecutableSHA256=digest, newPID=42)
override = Path({str(self.process_evidence_override)!r})
if override.exists():
    process.update(json.loads(override.read_text()))
if close_timeout:
    print(json.dumps({{"scenario": os.environ["MM_TEST_DRAFT_EXIT"],
                      **{runner.CLOSE_DIAGNOSTIC!r}, **process, "private": private}}))
    sys.exit(3)
timing_failure = Path({str(self.timing_failure)!r}).exists()
print(json.dumps({{
    "scenario": os.environ["MM_TEST_DRAFT_EXIT"],
    **process, "peerCheckedChannels": 3,
    "finalEditToExitActionMs": 230 if delayed else 18,
    "finalEditToObservedProcessExitMs": 250 if delayed else (140 if timing_failure else 32),
    "baselineStillOnDiskBeforeExitAction": not delayed,
    "quickExitConfirmed": not delayed and not timing_failure, "delayedQuitControl": delayed,
    "relayRejectedPostControlAttempts": 1, "clientMessagePostAttempts": 0, "peerNewPosts": 0,
    "exactDraftOnDiskAfterExit": True, "exactDraftRestored": True, "thirdChannelControlDetected": True,
    "private": private, "screenshot": sys.argv[3],
}}))
sys.exit(4 if timing_failure else 0)
""", encoding="utf-8")
        self.driver.chmod(0o700)
        self.args = SimpleNamespace(
            app=self.app, driver=self.driver, relay=Path(__file__).with_name("loopback_gate.py"),
            confirmed_uid=123, confirmed_home=self.root / "private-home",
            expected_driver_sha256=runner.sha256(self.driver),
            expected_executable_sha256=runner.sha256(executable),
            summary=self.root / "evidence.jsonl", scenario="quit-channel", delayed_control=False,
        )

    def run_with_stub(self):
        logs = io.StringIO()
        with patch.object(runner, "verify_console"), contextlib.redirect_stdout(logs):
            status = runner.run(self.args)
        self.assertNotIn(str(self.root), logs.getvalue())
        return status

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

    def test_each_invocation_runs_one_scenario(self):
        for mode in runner.MODES:
            with self.subTest(mode=mode):
                self.args.scenario = mode
                self.args.summary = self.root / f"{mode}.jsonl"
                self.assertEqual(self.run_with_stub(), 0)
                row, = self.read_evidence()
                self.assertEqual(row["scenario"], mode)
                self.assertIs(row["quickExitConfirmed"], True)
                self.assertEqual((row["oldPID"], row["newPID"]), (41, 42))
                self.assertEqual(row["driverSHA256"], self.args.expected_driver_sha256)
                self.assertEqual(row["executableSHA256"], self.args.expected_executable_sha256)
                self.assertEqual(row["newExecutableSHA256"], self.args.expected_executable_sha256)
                self.assertEqual(row["upstreamClientMessagePostAttempts"], 0)
        self.assertEqual(self.record.read_text().splitlines(),
                         [event for mode in runner.MODES for event in ("preflight", mode)])

    def test_delayed_control_is_a_separate_quit_channel_run(self):
        self.args.delayed_control = True
        self.args.scenario = "close-channel"
        with self.assertRaisesRegex(runner.RunFailed, "requires quit-channel"):
            self.run_with_stub()
        self.assertFalse(self.record.exists())
        self.args.scenario = "quit-channel"
        self.assertEqual(self.run_with_stub(), 0)
        delayed, = self.read_evidence()
        self.assertEqual(delayed["scenario"], "quit-channel")
        self.assertIs(delayed["quickExitConfirmed"], False)
        self.assertEqual(delayed["finalEditToExitActionMs"], 230)
        self.assertEqual(self.record.read_text().splitlines(), ["preflight", "quit-channel"])

    def test_quartz_refusal_stops_before_scenario(self):
        self.refusal.touch()
        with self.assertRaisesRegex(runner.RunFailed, "Quartz"):
            self.run_with_stub()
        self.assertEqual(self.record.read_text().splitlines(), ["preflight"])
        self.assertEqual(self.read_evidence(), [])

    def test_close_timeout_preserves_structured_exit_three(self):
        self.args.scenario = "close-thread"
        self.close_timeout.touch()
        argv = [
            "run_draft_exit.py", "--scenario", self.args.scenario,
            "--app", str(self.args.app), "--driver", str(self.args.driver), "--relay", str(self.args.relay),
            "--expected-executable-sha256", self.args.expected_executable_sha256,
            "--expected-driver-sha256", self.args.expected_driver_sha256,
            "--summary", str(self.args.summary), "--confirm-disposable-arm64-vm",
            "--confirmed-uid", str(self.args.confirmed_uid), "--confirmed-home", str(self.args.confirmed_home),
        ]
        with patch.object(runner, "verify_console"), patch.object(runner.signal, "signal"), patch.object(
            sys, "argv", argv,
        ), contextlib.redirect_stdout(io.StringIO()), self.assertRaises(SystemExit) as result:
            runner.main()
        self.assertEqual(result.exception.code, 3)
        row, = self.read_evidence()
        for key, value in runner.CLOSE_DIAGNOSTIC.items():
            self.assertEqual(row[key], value)
        self.assertEqual(row["scenario"], self.args.scenario)
        self.assertEqual(row["oldPID"], 41)
        self.assertEqual(row["executableSHA256"], self.args.expected_executable_sha256)
        self.assertNotIn("newPID", row)
        self.assertNotIn("newExecutableSHA256", row)
        self.assertIs(row["upstreamPostCheckPassed"], True)
        self.assertNotIn("exactDraftRestored", row)
        self.assertEqual(self.record.read_text().splitlines(), ["preflight", "close-thread"])

    def test_exit_three_cannot_label_a_quit_as_close(self):
        self.close_timeout.touch()
        with self.assertRaisesRegex(runner.RunFailed, "expected Close diagnostic"):
            self.run_with_stub()
        self.assertEqual(self.record.read_text().splitlines(), ["preflight", "quit-channel"])
        self.assertEqual(self.read_evidence(), [])

    def test_close_diagnostic_does_not_invent_zero_posts(self):
        self.args.scenario = "close-channel"
        self.close_timeout.touch()
        self.extra_post.touch()
        self.assertEqual(self.run_with_stub(), 3)
        row, = self.read_evidence()
        self.assertEqual(row["outcome"], "close_window_gone_process_alive")
        self.assertIs(row["upstreamPostCheckPassed"], False)
        self.assertNotIn("upstreamClientMessagePostAttempts", row)

    def test_close_rejects_unconfirmed_process_evidence(self):
        self.args.scenario = "close-channel"
        self.close_timeout.touch()
        for index, override in enumerate((
            {"executableSHA256": "0" * 64}, {"oldPID": True}, {"oldPID": 0}, {"newPID": 42},
        )):
            with self.subTest(override=override):
                self.args.summary = self.root / f"bad-close-{index}.jsonl"
                self.process_evidence_override.write_text(json.dumps(override))
                with self.assertRaisesRegex(runner.RunFailed, "did not identify the approved process"):
                    self.run_with_stub()
                self.assertEqual(self.read_evidence(), [])

    def test_success_rejects_wrong_relaunched_executable(self):
        self.process_evidence_override.write_text(json.dumps({"newExecutableSHA256": "0" * 64}))
        with self.assertRaisesRegex(runner.RunFailed, "did not match the candidate"):
            self.run_with_stub()
        self.assertEqual(self.read_evidence(), [])

    def test_timing_failure_records_ordinary_recovery_without_passing_quick_exit(self):
        self.timing_failure.touch()
        self.assertEqual(self.run_with_stub(), 4)
        row, = self.read_evidence()
        self.assertIs(row["quickExitConfirmed"], False)
        self.assertIs(row["ordinaryRecoveryConfirmed"], True)
        self.assertEqual(row["finalEditToExitActionMs"], 18)
        self.assertEqual(row["finalEditToObservedProcessExitMs"], 140)
        self.assertEqual((row["oldPID"], row["newPID"]), (41, 42))
        with self.assertRaisesRegex(runner.RunFailed, "timing or process change"):
            runner.summarize(row, self.args, "quit-channel", status=0)

    def test_timing_failure_does_not_confirm_recovery_without_upstream_check(self):
        self.timing_failure.touch()
        self.extra_post.touch()
        self.assertEqual(self.run_with_stub(), 4)
        row, = self.read_evidence()
        self.assertIs(row["ordinaryRecoveryConfirmed"], False)
        self.assertNotIn("upstreamClientMessagePostAttempts", row)

    def test_exit_milestones_are_diagnostic_only(self):
        sha = self.args.expected_executable_sha256
        mode = "quit-channel"
        editor, disk, before_action = runner.EXIT_MILESTONE_KEYS
        marks = {editor: 3, disk: 8, before_action: 12}
        proof = {
            "executableSHA256": sha, "newExecutableSHA256": sha, "oldPID": 41, "newPID": 42,
            "delayedQuitControl": False, "baselineStillOnDiskBeforeExitAction": True,
            "quickExitConfirmed": False, "finalEditToExitActionMs": 80,
            "finalEditToObservedProcessExitMs": 140, "exactDraftOnDiskAfterExit": True,
            "exactDraftRestored": True, "thirdChannelControlDetected": True,
            "clientMessagePostAttempts": 0, "peerNewPosts": 0,
            "relayRejectedPostControlAttempts": 1, "peerCheckedChannels": 3,
        }
        late = runner.summarize({**proof, **marks}, self.args, mode, status=4)
        self.assertEqual({key: late[key] for key in marks}, marks)
        for invalid in ({**marks, before_action: 81}, {**marks, editor: True},
                        {disk: 8}, {**marks, before_action: 7}):
            late = runner.summarize({**proof, **invalid}, self.args, mode, status=4)
            self.assertTrue(set(marks).isdisjoint(late))
        with self.assertRaises(runner.RunFailed):
            runner.summarize({**proof, **marks, "quickExitConfirmed": True}, self.args, mode)

        partial = {"scenario": mode, "failureStage": "before_exit", editor: 3, disk: 8}
        self.assertEqual(runner.driver_failure(json.dumps(partial).encode(), mode, sha), partial)

        focus, down_create, down_post, up_create, up_post = runner.QUIT_KEY_MILESTONE_KEYS
        key_marks = {focus: 12, down_create: 15, down_post: 39, up_create: 39, up_post: 80}
        measured = {**proof, **marks, **key_marks, "rawError": "private"}
        late = runner.summarize(measured, self.args, mode, status=4)
        self.assertEqual({key: late[key] for key in key_marks}, key_marks)
        self.assertNotIn("rawError", late)
        for invalid in ({**key_marks, focus: 11}, {**key_marks, up_create: 38},
                        {**key_marks, up_post: 81}, {**key_marks, down_post: True},
                        {**key_marks, down_post: "39"}, {**key_marks, down_post: 39.5},
                        {key: value for key, value in key_marks.items() if key != down_post}):
            with self.subTest(invalid=invalid):
                late = runner.summarize({**proof, **marks, **invalid}, self.args, mode, status=4)
                self.assertTrue(set(key_marks).isdisjoint(late))
                self.assertEqual({key: late[key] for key in marks}, marks)
        for other in (runner.exit_milestones(measured, "quit-thread"),
                      runner.exit_milestones({**measured, "delayedQuitControl": True}, mode),
                      runner.exit_milestones({**proof, **key_marks}, mode)):
            self.assertTrue(set(key_marks).isdisjoint(other))

        interrupted = {**partial, "failureStage": "exit_action", before_action: 12,
                       focus: 12, down_create: 15, down_post: 39}
        self.assertEqual(runner.driver_failure(json.dumps(interrupted).encode(), mode, sha), interrupted)

    def test_process_exit_note_is_independent_of_appkit_timing(self):
        marks = dict(zip(runner.EXIT_MILESTONE_KEYS, (1, 2, 3)))
        proof = {**marks, "finalEditToExitActionMs": 70, "finalEditToObservedProcessExitMs": 501}
        mode = "quit-channel"
        status = "processExitNoteStatus"
        note = "finalEditToProcessExitNoteMs"
        for sample in ({status: 0}, {status: 1}, {status: 2, note: 12}, {status: 2, note: 510}):
            self.assertEqual(runner.exit_milestones({**proof, **sample}, mode), {**marks, **sample})
        for sample in ({status: True}, {status: 2}, {status: 2, note: True},
                       {status: 2, note: 2}, {status: 2, note: 2**31}, {status: 1, note: 50}):
            self.assertEqual(runner.exit_milestones({**proof, **sample}, mode), marks)
        self.assertEqual(runner.exit_milestones({**proof, status: 1}, "quit-thread"), marks)
        self.assertEqual(runner.exit_milestones({**proof, status: 1, "delayedQuitControl": True}, mode), marks)

    def test_driver_failure_reports_only_validated_stage_and_process(self):
        mode = "close-thread"
        sha = self.args.expected_executable_sha256
        record = {"scenario": mode, "failureStage": "exit_wait", "oldPID": 41,
                  "executableSHA256": sha, "private": "/private/fixture"}
        output = json.dumps(record).encode() + b"\n"
        result = SimpleNamespace(returncode=1, stdout=output)
        log = io.StringIO()
        with patch.object(runner.subprocess, "run", return_value=result), contextlib.redirect_stdout(log):
            with self.assertRaisesRegex(runner.RunFailed, "driver exited with status 1"):
                runner.run_driver(self.args, mode, self.root, {})
        self.assertEqual(json.loads(log.getvalue()),
                         {"outcome": "draft_exit_failure", "scenario": mode, "failureStage": "exit_wait",
                          "oldPID": 41, "executableSHA256": sha})
        for invalid in (
            {**record, "failureStage": "/private/fixture"},
            {**record, "oldPID": True},
            {**record, "executableSHA256": "0" * 64},
            {**record, "newPID": 41, "newExecutableSHA256": sha},
            {**record, "scenario": "quit-thread"},
        ):
            with self.subTest(invalid=invalid):
                self.assertIsNone(runner.driver_failure(json.dumps(invalid).encode(), mode, sha))
