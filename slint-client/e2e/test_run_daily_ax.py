import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from run_daily_ax import DAILY_DRIVER_STAGES, DailyFailure, driver_stage, run, run_driver


class DailyDiagnosticTest(unittest.TestCase):
    def test_only_complete_allowlisted_records_are_candidates(self):
        for stage in DAILY_DRIVER_STAGES:
            self.assertEqual(driver_stage(b"POSTROOM_DAILY_STAGE=" + stage + b"\n"), stage.decode("ascii"))
        stderr = (b"POSTROOM_DAILY_STAGE=login\n"
                  b"prefix POSTROOM_DAILY_STAGE=send\n"
                  b"POSTROOM_DAILY_STAGE=arm\r\n"
                  b"POSTROOM_DAILY_STAGE=quit extra\n"
                  b"POSTROOM_DAILY_STAGE=https://synthetic.invalid/secret\n"
                  b"POSTROOM_DAILY_STAGE=complete")
        self.assertEqual(driver_stage(stderr), "arm")
        for invalid in (None, b"", b"POSTROOM_DAILY_STAGE=login", b"POSTROOM_DAILY_STAGE=login\r",
                        b"POSTROOM_DAILY_STAGE=\xff\n", b"POSTROOM_DAILY_STAGE= login\n"):
            self.assertEqual(driver_stage(invalid), "runner_driver_unreported")

    @patch("run_daily_ax.subprocess.run")
    def test_failure_uses_stderr_and_never_uses_stdout_or_free_text(self, execute):
        execute.return_value = subprocess.CompletedProcess(
            [], 1, b"POSTROOM_DAILY_STAGE=complete\n",
            b"POSTROOM_DAILY_STAGE=identity\nraw synthetic token and URL\n",
        )
        with self.assertRaises(DailyFailure) as failure:
            run_driver(["driver"], {})
        self.assertEqual(str(failure.exception), "Daily AX failed at identity.")
        self.assertEqual(execute.call_args.kwargs["stderr"], subprocess.PIPE)

    @patch("run_daily_ax.subprocess.run")
    def test_timeout_keeps_the_last_complete_stage_from_partial_stderr(self, execute):
        execute.side_effect = subprocess.TimeoutExpired(
            ["driver", "private-path"], 180, output=b"synthetic-token",
            stderr=b"POSTROOM_DAILY_STAGE=thread_panel\nPOSTROOM_DAILY_STAGE=peer_reply",
        )
        with self.assertRaises(DailyFailure) as failure:
            run_driver(["driver"], {})
        self.assertEqual(str(failure.exception), "Daily AX timed out at thread_panel.")
        execute.side_effect = subprocess.TimeoutExpired(["driver"], 180)
        with self.assertRaisesRegex(DailyFailure, r"^Daily AX timed out at runner_driver_unreported\.$"):
            run_driver(["driver"], {})

    @patch("run_daily_ax.subprocess.run")
    def test_success_stdout_is_returned_without_stderr(self, execute):
        execute.return_value = subprocess.CompletedProcess(
            [], 0, b'{"ok": true}', b"POSTROOM_DAILY_STAGE=complete\nraw synthetic token\n")
        self.assertEqual(run_driver(["driver"], {}), b'{"ok": true}')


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
        self.driver = self.enterContext(patch("run_daily_ax.run_driver", return_value=b"{}"))
        self.enterContext(patch("run_daily_ax.Thread"))

    def assert_phase(self, stage):
        with self.assertRaises(DailyFailure) as failure:
            run(self.args)
        self.assertEqual(str(failure.exception), f"Daily AX failed at {stage}.")
        self.assertFalse(self.args.summary.exists())

    def test_preflight_has_its_own_fixed_phase(self):
        self.preflight.side_effect = OSError("private preflight path")
        self.assert_phase("runner_preflight")
        self.server.assert_not_called()

    def test_server_setup_has_its_own_fixed_phase(self):
        self.server.side_effect = OSError("private socket address")
        self.assert_phase("runner_fixture")

    def test_invalid_receipt_is_not_attributed_to_swift(self):
        self.driver.return_value = b"private fixture content"
        self.assert_phase("runner_receipt")
        self.server.return_value.drain.assert_called_once()

    @patch("run_daily_ax.validate_receipt", return_value={})
    def test_server_errors_after_driver_success_have_fixed_phases(self, _):
        fixture_server = self.server.return_value
        fixture_server.drain.side_effect = OSError("private socket address")
        self.assert_phase("runner_server_drain")
        fixture_server.drain.side_effect = None
        fixture_server.evidence.side_effect = ValueError("private message")
        self.assert_phase("runner_server_evidence")


if __name__ == "__main__":
    unittest.main()
