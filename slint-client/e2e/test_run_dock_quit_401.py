import http.client
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import run_dock_quit_401 as dock


DIGEST = "b" * 64
PIDS = (42, 43)
MARKERS = (
    b"POSTROOM_DOCK401_STAGE=identity\nPOSTROOM_DOCK401_ORIGINAL_PID=42\n"
    b"POSTROOM_DOCK401_STAGE=relaunch\nPOSTROOM_DOCK401_REOPENED_PID=43\n"
)


def proof(outcome, scenario=dock.DOCK):
    result = {
        "scenario": scenario, "executableSHA256": DIGEST, "oldPID": 42, "newPID": 43,
        "outcome": outcome, "quitVetoConfirmed": outcome == "held_restored",
        "exactFileAfterExit": True, "exactEditorAfterRelaunch": True,
        "oldPIDExited": True, "newPIDExited": True, "private": "must not appear",
    }
    if scenario == dock.COMMAND_Q:
        before, after, first_result = {
            "already_on_disk": ("exact", "exact", "exited"),
            "saved_during_quit": ("absent", "exact", "exited"),
            "held_restored": ("absent", "absent", "warning"),
        }[outcome]
        result.update(draftBeforeFirstQuit=before, draftAfterFirstQuit=after, firstQuitResult=first_result,
                      freshLoginInNewPID=outcome != "held_restored")
    return json.dumps(result).encode()


class DockQuitRunnerTests(unittest.TestCase):
    def setUp(self):
        scratch = self.enterContext(tempfile.TemporaryDirectory())
        self.directory = Path(scratch) / "fixture"
        self.args = SimpleNamespace(driver=Path(sys.executable), expected_executable_sha256=DIGEST,
                                    confirmed_home=Path(scratch), confirmed_uid=os.getuid())

    def test_driver_markers_are_scoped_and_timeout_ignores_partial_line(self):
        stderr = MARKERS + b"private\nPOSTROOM_DOCK401_STAGE=reopened_exit\nPOSTROOM_DOCK401_STAGE=receipt"
        with patch.object(dock.subprocess, "run", side_effect=subprocess.TimeoutExpired("secret", 180, stderr=stderr)):
            with self.assertRaises(dock.DockFailure) as failure:
                dock.run_driver(["driver"], {})
        self.assertEqual(str(failure.exception), "Dock Quit timed out at reopened_exit (verified PIDs: 42, 43).")
        self.assertEqual(dock.diagnostics(MARKERS + b"POSTROOM_DOCK401_REOPENED_PID=99\n")[1], (42, None))

    def test_all_expiry_markers_are_reported_with_only_the_original_pid(self):
        for stage in (
            "expiry_fixture", "expiry_focus", "expiry_editor", "expiry_login",
            "expiry_draft_read", "expiry_draft_bytes", "expiry_warning",
            "expiry_fixture_io", "expiry_fixture_status", "expiry_fixture_framing", "expiry_fixture_json",
            "expiry_fixture_releasing", "expiry_fixture_unexpected", "expiry_fixture_failed",
            "expiry_fixture_stopped", "expiry_fixture_hold_timeout", "expiry_fixture_release_state",
            "expiry_fixture_client_closed", "expiry_fixture_write_error", "expiry_ax_tree",
        ):
            with self.subTest(stage=stage):
                stderr = (b"POSTROOM_DOCK401_STAGE=identity\nPOSTROOM_DOCK401_ORIGINAL_PID=42\n"
                          + dock.STAGE_PREFIX + stage.encode("ascii") + b"\nprivate stderr\n"
                          + dock.STAGE_PREFIX + b"expiry_fixture_client_closed private detail\n"
                          + dock.STAGE_PREFIX + b"reopened_exit")
                result = subprocess.CompletedProcess(["driver"], 1, b"", stderr)
                with patch.object(dock.subprocess, "run", return_value=result):
                    with self.assertRaises(dock.DockFailure) as failure:
                        dock.run_driver(["driver"], {})
                self.assertEqual(
                    str(failure.exception),
                    f"Dock Quit failed at {stage} (verified PIDs: 42, unavailable).",
                )

    def test_expiry_failure_with_no_reopened_pid_skips_drain(self):
        failure = dock.DockFailure("expiry_draft_bytes", (42, None))
        with patch.object(dock, "run_driver", side_effect=failure), patch.object(dock, "HTTPConnection") as http:
            with self.assertRaises(dock.DockFailure) as observed:
                dock.run_isolated(self.args, Path("app"), self.directory)
        http.assert_not_called()
        self.assertFalse((self.directory / "final.json").exists())
        self.assertEqual(
            str(observed.exception),
            "Dock Quit failed at expiry_draft_bytes (verified PIDs: 42, unavailable)."
            " Fixture drain skipped because both verified app exits could not be confirmed.",
        )

    def test_dock_ax_diagnostics_are_scoped_and_allowlisted(self):
        prefix = (b"POSTROOM_DOCK401_STAGE=identity\nPOSTROOM_DOCK401_ORIGINAL_PID=42\n"
                  b"POSTROOM_DOCK401_STAGE=first_dock_quit\n")
        for code in dock.DOCK_AX_CODES:
            with self.subTest(code=code):
                stderr = prefix + dock.DOCK_AX_PREFIX + code + b"\n" + dock.DOCK_AX_PREFIX + b"private text\n"
                result = subprocess.CompletedProcess(["driver"], 1, b"", stderr)
                with patch.object(dock.subprocess, "run", return_value=result):
                    with self.assertRaises(dock.DockFailure) as failure:
                        dock.run_driver(["driver"], {})
                self.assertEqual(
                    str(failure.exception),
                    f"Dock Quit failed at first_dock_quit (verified PIDs: 42, unavailable). Dock AX: {code.decode()}.",
                )
        self.assertIsNone(dock.diagnostics(prefix + dock.DOCK_AX_PREFIX + b"pressRejected")[2])
        self.assertIsNone(dock.diagnostics(
            prefix + dock.DOCK_AX_PREFIX + b"pressRequested\nPOSTROOM_DOCK401_STAGE=first_outcome\n"
        )[2])

    def test_outcomes_keep_separate_meanings_and_allowlist_fields(self):
        for outcome in dock.OUTCOMES:
            with self.subTest(outcome=outcome):
                evidence = dock.validate_receipt(proof(outcome), PIDS, DIGEST)
                self.assertEqual(evidence["quitVetoConfirmed"], outcome == "held_restored")
                self.assertEqual(evidence["explicitRestoreAfterKeepEditing"], outcome == "held_restored")
                self.assertEqual(evidence["fileAlreadyWrittenBeforeFirstQuit"], outcome == "already_on_disk")
                self.assertNotIn("private", evidence)
        with self.assertRaises(dock.RunFailed):
            dock.validate_receipt(proof("held_restored"), (42, 44), DIGEST)

    def test_command_q_keeps_saved_and_held_evidence_separate(self):
        for outcome in dock.OUTCOMES:
            with self.subTest(outcome=outcome):
                result = proof(outcome, dock.COMMAND_Q)
                evidence = dock.validate_receipt(result, PIDS, DIGEST, dock.COMMAND_Q)
                self.assertEqual(evidence["explicitRestoreAfterKeepEditing"], outcome == "held_restored")
                self.assertEqual(evidence["freshLoginInNewPID"], outcome != "held_restored")
        with self.assertRaises(dock.RunFailed):
            dock.validate_receipt(proof("held_restored"), PIDS, DIGEST, dock.COMMAND_Q)

    def test_command_q_rejects_lost_or_uncertain_draft_and_false_veto(self):
        baseline = json.loads(proof("saved_during_quit", dock.COMMAND_Q))
        for change in (
            {"draftAfterFirstQuit": "absent"}, {"draftAfterFirstQuit": "other"},
            {"firstQuitResult": "timeout"}, {"freshLoginInNewPID": False}, {"outcome": "held_restored"},
            {"quitVetoConfirmed": True},
        ):
            with self.subTest(change=change), self.assertRaises(dock.RunFailed):
                dock.validate_receipt(json.dumps(baseline | change), PIDS, DIGEST, dock.COMMAND_Q)

    def test_first_quit_diagnostics_report_loss_and_timeout_without_values(self):
        prefix = (
            MARKERS.split(b"POSTROOM_DOCK401_STAGE=relaunch")[0]
            + b"POSTROOM_DOCK401_STAGE=first_command_quit\nPOSTROOM_DOCK401_FIRST_BEFORE=absent\n"
            + b"POSTROOM_DOCK401_STAGE=first_outcome\n"
        )
        for result, after, stage in (
            (b"exited", b"other", b"first_draft_not_preserved"),
            (b"timeout", b"absent", b"first_quit_timeout"),
        ):
            stderr = (prefix + b"POSTROOM_DOCK401_FIRST_QUIT=" + result + b"\nprivate draft\n"
                      + b"POSTROOM_DOCK401_FIRST_AFTER=" + after + b"\n" + dock.STAGE_PREFIX + stage + b"\n")
            completed = subprocess.CompletedProcess(["driver"], 1, b"", stderr)
            with patch.object(dock.subprocess, "run", return_value=completed), self.assertRaises(dock.DockFailure) as error:
                dock.run_driver(["driver"], {})
            self.assertEqual(error.exception.stage, stage.decode())
            self.assertEqual(error.exception.timed_out, result == b"timeout")
            self.assertEqual(error.exception.first_quit, ("absent", result.decode(), after.decode()))
            self.assertNotIn("private draft", str(error.exception))
        self.assertEqual(dock.first_quit_diagnostics(prefix + b"POSTROOM_DOCK401_FIRST_QUIT=exited"),
                         ("absent", "unavailable", "unavailable"))
        self.assertIsNone(dock.first_quit_diagnostics(prefix + b"POSTROOM_DOCK401_FIRST_QUIT=private value\n"))

    def test_command_q_prepares_a_distinct_driver_entry(self):
        source = self.directory.parent / "command-q.swift"
        dock.prepare(source, dock.COMMAND_Q)
        driver = source.read_text()
        self.assertIn('if args.dropFirst().first == "--command-quit-401"', driver)
        self.assertIn("scenarioPath: args[3], commandQ: true)", driver)
        self.assertNotIn('if args.dropFirst().first == "--dock-quit-401"', driver)

    def test_after_both_verified_pids_exit_fixture_returns_final_zero(self):
        def driver(command, env):
            self.assertEqual(command[1], "--dock-quit-401")
            self.assertEqual(command[3], self.directory / "scenario.json")
            self.assertRegex(env["MM_TEST_URL"], r"^http://127\.0\.0\.1:\d+/$")
            self.assertRegex(env["MM_TEST_DOCK401_USER_ID"], r"^[a-f0-9]{26}$")
            self.assertRegex(env["MM_TEST_DOCK401_CONTROL_TOKEN"], r"^[a-f0-9]{26}$")
            self.assertNotIn("MM_TEST_TOKEN_B", env)
            return proof("already_on_disk"), PIDS

        with patch.object(dock, "run_driver", side_effect=driver), patch.object(dock, "pids_exited", return_value=True):
            result = dock.run_isolated(self.args, Path("app"), self.directory)
        self.assertEqual(result["messagePostAttempts"], 0)
        final = json.loads((self.directory / "final.json").read_text())
        self.assertEqual(final["runID"], json.loads((self.directory / "ready.json").read_text())["runID"])
        self.assertNotIn("runID", result)

    def test_live_verified_pid_prevents_drain(self):
        self.assertFalse(dock.pids_exited((os.getpid(), 43)))
        with patch.object(dock, "run_driver", return_value=(proof("held_restored"), PIDS)), \
                patch.object(dock, "pids_exited", return_value=False):
            with self.assertRaisesRegex(dock.DockFailure, "runner_app_exit"):
                dock.run_isolated(self.args, Path("app"), self.directory)
        self.assertFalse((self.directory / "final.json").exists())

    def test_command_q_saved_exit_runs_through_the_zero_post_drain(self):
        output = proof("saved_during_quit", dock.COMMAND_Q)
        with patch.object(dock, "run_driver", return_value=(output, PIDS)) as driver, \
                patch.object(dock, "pids_exited", return_value=True) as exited:
            result = dock.run_isolated(self.args, Path("app"), self.directory, dock.COMMAND_Q)
        self.assertEqual(driver.call_args.args[0][1], "--command-quit-401")
        exited.assert_called_once_with(PIDS)
        self.assertEqual(result["messagePostAttempts"], 0)
        self.assertTrue(result["freshLoginInNewPID"])
        self.assertFalse(result["quitVetoConfirmed"])

    def test_driver_timeout_remains_primary_when_drain_has_a_nonzero_post_count(self):
        def driver(_, env):
            port = int(env["MM_TEST_URL"].rsplit(":", 1)[1][:-1])
            connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
            try:
                connection.request("POST", "/api/v4/posts", b"{")
                response = connection.getresponse()
                self.assertEqual(response.status, 403)
                response.read()
            finally:
                connection.close()
            raise dock.DockFailure("reopened_exit", PIDS, timed_out=True)

        with patch.object(dock, "run_driver", side_effect=driver), patch.object(dock, "pids_exited", return_value=True):
            with self.assertRaises(dock.DockFailure) as failure:
                dock.run_isolated(self.args, Path("app"), self.directory)
        self.assertEqual(str(failure.exception), "Dock Quit timed out at reopened_exit (verified PIDs: 42, 43)."
                         " Fixture drain could not be confirmed.")
        self.assertEqual(json.loads((self.directory / "final.json").read_text())["messagePostAttempts"], 1)

    def test_rejects_mismatched_run_id_and_nonzero_fixture_exit(self):
        self.directory.mkdir()
        (self.directory / "final.json").write_text(json.dumps({"runID": "other", "messagePostAttempts": 0}))
        ready = {"port": 12345, "runID": "expected", "control": "secret"}
        for exit_code in (0, 1):
            with self.subTest(exit_code=exit_code), patch.object(dock, "pids_exited", return_value=True), \
                    patch.object(dock, "HTTPConnection") as connection:
                connection.return_value.getresponse.return_value.status = 202
                process = SimpleNamespace(wait=lambda timeout: exit_code)
                with self.assertRaisesRegex(dock.DockFailure, "runner_server_drain"):
                    dock.drain_fixture(self.directory, process, ready, PIDS)
            (self.directory / "final.json").write_text(json.dumps({"runID": "expected", "messagePostAttempts": 0}))
