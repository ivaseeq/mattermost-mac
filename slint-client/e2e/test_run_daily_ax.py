from http.client import HTTPConnection
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from daily_ax_fixture import DailyEvidenceError, DailyServer
from run_daily_ax import DAILY_DRIVER_STAGES, DailyFailure, driver_diagnostics, run, run_driver


class DailyDiagnosticTest(unittest.TestCase):
    def test_only_complete_allowlisted_records_are_candidates(self):
        for stage in DAILY_DRIVER_STAGES:
            self.assertEqual(driver_diagnostics(b"POSTROOM_DAILY_STAGE=" + stage + b"\n"), (stage.decode("ascii"), None))
        stderr = (b"POSTROOM_DAILY_STAGE=login\n"
                  b"prefix POSTROOM_DAILY_STAGE=send\n"
                  b"POSTROOM_DAILY_STAGE=arm\r\n"
                  b"POSTROOM_DAILY_STAGE=quit extra\n"
                  b"POSTROOM_DAILY_STAGE=https://synthetic.invalid/secret\n"
                  b"POSTROOM_DAILY_STAGE=complete")
        self.assertEqual(driver_diagnostics(stderr), ("arm", None))
        for invalid in (None, b"", b"POSTROOM_DAILY_STAGE=login", b"POSTROOM_DAILY_STAGE=login\r",
                        b"POSTROOM_DAILY_STAGE=\xff\n", b"POSTROOM_DAILY_STAGE= login\n"):
            self.assertEqual(driver_diagnostics(invalid), ("runner_driver_unreported", None))

    def test_pid_requires_a_complete_bounded_record_at_identity(self):
        identity = b"POSTROOM_DAILY_STAGE=identity\n"
        verified = b"POSTROOM_DAILY_VERIFIED_PID=42\n"
        self.assertEqual(driver_diagnostics(identity + verified + b"POSTROOM_DAILY_STAGE=arm\n"), ("arm", 42))
        for invalid in (verified, identity + verified.rstrip(b"\n"),
                        identity + b"POSTROOM_DAILY_VERIFIED_PID=2147483648\n",
                        identity + verified + b"POSTROOM_DAILY_VERIFIED_PID=43\n",
                        identity + b"POSTROOM_DAILY_VERIFIED_PID=42 token\n"):
            self.assertIsNone(driver_diagnostics(invalid)[1])

    @patch("run_daily_ax.subprocess.run")
    def test_failure_uses_stderr_and_never_uses_stdout_or_free_text(self, execute):
        execute.return_value = subprocess.CompletedProcess(
            [], 1, b"POSTROOM_DAILY_STAGE=complete\n",
            b"POSTROOM_DAILY_STAGE=identity\nraw synthetic token and URL\n",
        )
        with self.assertRaises(DailyFailure) as failure:
            run_driver(["driver"], {})
        self.assertEqual(str(failure.exception), "Daily AX failed at identity (verified PID: unavailable).")
        self.assertEqual(execute.call_args.kwargs["stderr"], subprocess.PIPE)

    @patch("run_daily_ax.subprocess.run")
    def test_channel_search_failures_keep_fixed_stages_and_ignore_raw_ax_values(self, execute):
        prefix = b"POSTROOM_DAILY_STAGE="
        identity = prefix + b"identity\nPOSTROOM_DAILY_VERIFIED_PID=5052\n"
        for stage in (
            b"channel_search_baseline", b"channel_search_tree_unavailable",
            b"channel_search_input_missing", b"channel_search_ambiguous",
            b"channel_search_focus", b"channel_search_write", b"channel_search_readback",
            b"channel_search_filter", b"channel_search_target", b"channel_search_press",
            b"channel_history",
        ):
            stderr = (identity + prefix + stage + b"\nAXValue=private fixture marker\n"
                      + prefix + b"channel_search_target=private fixture marker\n"
                      + prefix + b"complete")
            execute.return_value = subprocess.CompletedProcess([], 1, b"", stderr)
            with self.subTest(stage=stage), self.assertRaises(DailyFailure) as failure:
                run_driver(["driver"], {})
            self.assertEqual(str(failure.exception),
                             f"Daily AX failed at {stage.decode()} (verified PID: 5052).")

    @patch("run_daily_ax.subprocess.run")
    def test_timeout_keeps_the_last_complete_stage_from_partial_stderr(self, execute):
        execute.side_effect = subprocess.TimeoutExpired(
            ["driver", "private-path"], 180, output=b"synthetic-token",
            stderr=(b"POSTROOM_DAILY_STAGE=identity\nPOSTROOM_DAILY_VERIFIED_PID=42\n"
                    b"POSTROOM_DAILY_STAGE=return_probe_readback\nPOSTROOM_DAILY_STAGE=return_probe_caret"),
        )
        with self.assertRaises(DailyFailure) as failure:
            run_driver(["driver"], {})
        self.assertEqual(str(failure.exception), "Daily AX timed out at return_probe_readback (verified PID: 42).")
        execute.side_effect = subprocess.TimeoutExpired(["driver"], 180)
        with self.assertRaisesRegex(DailyFailure, r"^Daily AX timed out at runner_driver_unreported \(verified PID: unavailable\)\.$"):
            run_driver(["driver"], {})

    def test_real_child_timeout_preserves_only_the_fixed_diagnostic(self):
        execute = subprocess.run
        code = ("import sys,time; "
                "sys.stderr.write('POSTROOM_DAILY_STAGE=identity\\nPOSTROOM_DAILY_VERIFIED_PID=42\\n"
                "POSTROOM_DAILY_STAGE=quit\\nprivate text\\nPOSTROOM_DAILY_STAGE=complete'); "
                "sys.stderr.flush(); time.sleep(20)")
        with patch("run_daily_ax.subprocess.run",
                   side_effect=lambda *args, **kwargs: execute(*args, **(kwargs | {"timeout": 1}))):
            with self.assertRaises(DailyFailure) as failure:
                run_driver([sys.executable, "-c", code], os.environ.copy())
        self.assertEqual(str(failure.exception), "Daily AX timed out at quit (verified PID: 42).")

    @patch("run_daily_ax.subprocess.run")
    def test_success_stdout_is_returned_without_stderr(self, execute):
        execute.return_value = subprocess.CompletedProcess(
            [], 0, b'{"ok": true}', b"POSTROOM_DAILY_STAGE=complete\nraw synthetic token\n")
        self.assertEqual(run_driver(["driver"], {}), (b'{"ok": true}', None))


class DailyRunnerPhaseTest(unittest.TestCase):
    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        driver = root / "driver"
        app = root / "app"
        driver.touch()
        app.mkdir()
        self.args = SimpleNamespace(driver=driver, app=app, summary=root / "evidence.json",
                                    expected_driver_sha256="b" * 64, expected_executable_sha256="a" * 64)
        self.enterContext(patch.dict(os.environ, {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
                                                "RUNNER_OS": "macOS", "RUNNER_ARCH": "ARM64"}))
        self.preflight = self.enterContext(patch("run_daily_ax.preflight"))
        self.enterContext(patch("run_daily_ax.verified_executable"))
        self.enterContext(patch("run_daily_ax.console_environment", return_value={}))
        self.server = self.enterContext(patch("run_daily_ax.DailyServer"))
        self.server.return_value.fixture.scenario.return_value = {"scenario": "synthetic"}
        self.server.return_value.fixture_checks.return_value = {"listenerDrained": True, "earlyMessagePostAttempts": 0}
        self.driver = self.enterContext(patch("run_daily_ax.run_driver", return_value=(b"{}", 42)))
        self.worker = self.enterContext(patch("run_daily_ax.Thread"))

    def assert_phase(self, stage, pid="unavailable", checks=None):
        with self.assertRaises(DailyFailure) as failure:
            run(self.args)
        message = f"Daily AX failed at {stage} (verified PID: {pid})."
        if checks is not None:
            message += f" Fixture checks: {json.dumps(checks, sort_keys=True, separators=(',', ':'))}."
        self.assertEqual(str(failure.exception), message)
        self.assertFalse(self.args.summary.exists())

    def test_preflight_has_its_own_fixed_phase(self):
        self.preflight.side_effect = OSError("private preflight path")
        self.assert_phase("runner_preflight")
        self.server.assert_not_called()

    def test_server_setup_has_its_own_fixed_phase(self):
        self.server.side_effect = OSError("private socket address")
        self.assert_phase("runner_fixture")

    def test_invalid_receipt_is_not_attributed_to_swift(self):
        self.driver.return_value = (b"private fixture content", 42)
        self.assert_phase("runner_receipt", 42, {"listenerDrained": True, "earlyMessagePostAttempts": 0,
                                                 "driverObservationComplete": False})
        self.server.return_value.drain.assert_called_once()

    def test_driver_timeout_keeps_verified_stage_and_pid_when_drain_fails(self):
        self.driver.side_effect = run_driver
        self.server.return_value.drain.side_effect = OSError("private cleanup detail")
        self.server.return_value.fixture_checks.return_value = {"listenerDrained": False, "earlyMessagePostAttempts": 0}
        timeout = subprocess.TimeoutExpired(
            ["driver", "private path"], 180, output=b"private stdout",
            stderr=(b"POSTROOM_DAILY_STAGE=identity\nPOSTROOM_DAILY_VERIFIED_PID=42\n"
                    b"POSTROOM_DAILY_STAGE=quit\nprivate stderr\nPOSTROOM_DAILY_STAGE=complete"),
        )
        with patch("run_daily_ax.subprocess.run", side_effect=timeout), self.assertRaises(DailyFailure) as failure:
            run(self.args)
        self.assertEqual(str(failure.exception),
                         'Daily AX timed out at quit (verified PID: 42). Cleanup failed at runner_server_drain. '
                         'Fixture checks: {"driverObservationComplete":false,"earlyMessagePostAttempts":0,'
                         '"listenerDrained":false}.')
        self.server.return_value.drain.assert_called_once()
        self.assertFalse(self.args.summary.exists())

    @patch("run_daily_ax.validate_receipt", return_value={})
    def test_server_errors_after_driver_success_have_fixed_phases(self, _):
        fixture_server = self.server.return_value
        fixture_server.drain.side_effect = OSError("private socket address")
        fixture_server.fixture_checks.return_value = {"listenerDrained": False, "earlyMessagePostAttempts": 0}
        self.assert_phase("runner_server_drain", 42, {"listenerDrained": False, "earlyMessagePostAttempts": 0,
                                                      "driverObservationComplete": True})
        fixture_server.drain.side_effect = None
        fixture_server.evidence.side_effect = ValueError("private message")
        self.assert_phase("runner_server_evidence", 42)

    @patch("run_daily_ax.validate_receipt", return_value={})
    def test_completed_fixture_failure_reports_fixed_checks_and_pid(self, _):
        fixture_server = self.server.return_value

        def reject_evidence():
            fixture_server.drain.assert_called_once()
            raise DailyEvidenceError({
                "earlyMessagePostAttempts": 1, "listenerDrained": True, "webSocketAuthenticated": False,
                "private field": 1, "logoutResponses": "private value",
            }, ("earlyMessagePostAttempts", "private reason"))

        fixture_server.evidence.side_effect = reject_evidence
        with self.assertRaises(DailyFailure) as failure:
            run(self.args)
        self.assertEqual(str(failure.exception),
                         'Daily AX failed at runner_server_evidence (verified PID: 42). Fixture checks: '
                         '{"driverObservationComplete":true,"earlyMessagePostAttempts":1,'
                         '"failedChecks":["earlyMessagePostAttempts"],"listenerDrained":true,'
                         '"webSocketAuthenticated":false}.')
        self.server.return_value.drain.assert_called_once()
        self.assertFalse(self.args.summary.exists())

    def test_driver_failure_reports_early_post_without_acceptance(self):
        self.server.side_effect = DailyServer
        self.worker.side_effect = Thread

        def fail_after_post(_command, env):
            port = int(env["MM_TEST_URL"].rstrip("/").rsplit(":", 1)[1])
            with self.subTest("early client POST"):
                connection = HTTPConnection("127.0.0.1", port, timeout=2)
                try:
                    connection.request("POST", "/api/v4/posts", b"{}",
                                       {"Authorization": f"Bearer {env['MM_TEST_TOKEN_A']}"})
                    self.assertEqual(connection.getresponse().status, 403)
                finally:
                    connection.close()
            raise DailyFailure("Daily AX failed at return_probe_mode_not_ready (verified PID: 42).")

        self.driver.side_effect = fail_after_post
        with self.assertRaises(DailyFailure) as failure:
            run(self.args)
        prefix = "Daily AX failed at return_probe_mode_not_ready (verified PID: 42). Fixture checks: "
        report = str(failure.exception)
        self.assertTrue(report.startswith(prefix))
        checks = json.loads(report.removeprefix(prefix).removesuffix("."))
        self.assertEqual(checks["clientMessagePostAttempts"], 1)
        self.assertEqual(checks["earlyMessagePostAttempts"], 1)
        self.assertTrue(checks["listenerDrained"])
        self.assertFalse(checks["driverObservationComplete"])
        self.assertFalse(self.args.summary.exists())


if __name__ == "__main__":
    unittest.main()
