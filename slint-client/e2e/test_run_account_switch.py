from contextlib import redirect_stderr
from io import StringIO
import json
import socket
import subprocess
import sys
import unittest
from http.client import HTTPConnection
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event
from unittest.mock import patch
from urllib.parse import urlsplit

from run_account_switch import (
    BRANCH, HERE, HOOK, OFFLINE_DRIVER_STAGES, OfflineSwitchFailure, RunFailed, SwitchServer,
    installation, main, offline_driver_diagnostics, post_checks, post_control, prepare, run_offline_driver,
    snapshot, switch_installations, twin_installations, zero_posts,
)


class AccountSwitchFixtureTests(unittest.TestCase):
    def test_prepared_driver_preserves_preflight_and_the_base_driver(self):
        source = (HERE / "macos.swift").read_text()
        with TemporaryDirectory() as directory:
            path = Path(directory) / "driver.swift"
            prepare(path)
            prepared = path.read_text()
        prefix, scenario = prepared.split("\n// Appended to a scratch copy", 1)
        self.assertEqual(prefix.replace(HOOK + BRANCH, HOOK), source)
        self.assertIn('if args.dropFirst().first == "--draft-exit-preflight"', prefix)
        self.assertIn("try requireDraftExitSession(", scenario)
        self.assertIn("try requireFreshDraftExitProfile()", scenario)

    def test_equal_ids_keep_histories_and_credential_scopes_distinct(self):
        a, b = twin_installations()
        self.assertEqual((a.author["id"], a.team["id"], a.channel), (b.author["id"], b.team["id"], b.channel))
        self.assertNotEqual(a.token_a, b.token_a)
        self.assertNotEqual(a.password, b.password)
        self.assertNotEqual(a.posts[a.root]["message"], b.posts[b.root]["message"])
        with installation(a) as left, installation(b) as right:
            for server in (left, right):
                post_control(server)
            baselines = [snapshot(server) for server in (left, right)]
        self.assertEqual([zero_posts(server, baseline) for server, baseline in zip((left, right), baselines)], [0, 0])

    def test_complete_post_queued_before_accept_invalidates_zero(self):
        fixture, _ = twin_installations()
        fixture.create_post(None, None, empty=True)
        with SwitchServer(fixture) as server:
            baseline = snapshot(server)
            with socket.create_connection(("127.0.0.1", server.server_port), timeout=2) as client:
                client.sendall(b"POST /api/v4/posts HTTP/1.0\r\nContent-Length: 2\r\n\r\n{}")
                client.shutdown(socket.SHUT_WR)
                server.drain()
            self.assertEqual(fixture.stats()["attempts"], 2)
            with self.assertRaises(RunFailed):
                zero_posts(server, baseline)

    def test_equal_ids_do_not_authorize_requests_at_the_other_port(self):
        a, b = twin_installations()
        with installation(b) as right:
            post_control(right)
            baseline = snapshot(right)
            connection = HTTPConnection("127.0.0.1", right.server_port, timeout=2)
            try:
                connection.request("GET", "/api/v4/users/me", headers={"Authorization": f"Bearer {a.token_a}"})
                response = connection.getresponse()
                response.read()
                self.assertEqual(response.status, 401)
            finally:
                connection.close()
        with self.assertRaises(RunFailed):
            zero_posts(right, baseline)

    def test_backlog_post_on_b_keeps_a_zero_and_rejects_pair(self):
        a, b = twin_installations()
        with installation(a) as left, SwitchServer(b) as right:
            post_control(left)
            b.create_post(None, None, empty=True)
            baselines = [snapshot(server) for server in (left, right)]
            with socket.create_connection(("127.0.0.1", right.server_port), timeout=2) as client:
                # The request is accepted from the backlog only by drain.
                client.sendall(b"POST /api/v4/posts HTTP/1.0\r\nContent-Length: 2\r\n\r\n{")
                client.shutdown(socket.SHUT_WR)
                right.drain()
        self.assertEqual(zero_posts(left, baselines[0]), 0)
        self.assertEqual(b.stats()["attempts"], 2)
        with self.assertRaises(RunFailed):
            zero_posts(right, baselines[1])


class OfflineSwitchDiagnosticTests(unittest.TestCase):
    def test_history_change_is_visible_with_unchanged_post_counters(self):
        _, fixture = twin_installations()
        with installation(fixture, track_post_headers=True) as server:
            post_control(server)
            baseline = snapshot(server)
            with fixture.lock:
                fixture.posts[fixture.root]["message"] = "Changed synthetic history"
        checks = post_checks(server, baseline)
        self.assertTrue(checks["listenerDrained"])
        self.assertTrue(checks["postStatsUnchanged"])
        self.assertFalse(checks["postHistoryUnchanged"])
        self.assertFalse(checks["zeroClientPostsConfirmed"])

    def test_b_counts_a_post_before_reading_its_body_and_rejects_it_after_drain(self):
        _, fixture = twin_installations()
        observed = Event()
        with installation(fixture, track_post_headers=True) as server:
            post_control(server)
            baseline = snapshot(server)
            with self.assertRaises(RunFailed):
                zero_posts(server, baseline)
            original = server.observe_post_headers

            def observe_headers():
                original()
                observed.set()

            with patch.object(server, "observe_post_headers", side_effect=observe_headers):
                with socket.create_connection(("127.0.0.1", server.server_port), timeout=2) as client:
                    client.sendall(b"POST /api/v4/posts HTTP/1.0\r\nContent-Length: 2\r\n\r\n")
                    self.assertTrue(observed.wait(2))
                    self.assertEqual(server.post_header_attempts, 2)
                    self.assertEqual(fixture.stats()["attempts"], 1)
                    client.shutdown(socket.SHUT_WR)
        self.assertTrue(server.drained)
        self.assertEqual(fixture.stats()["attempts"], 2)
        with self.assertRaises(RunFailed):
            zero_posts(server, baseline)

    def test_only_complete_allowlisted_markers_and_a_verified_pid_are_reported(self):
        for stage in OFFLINE_DRIVER_STAGES:
            self.assertEqual(
                offline_driver_diagnostics(b"POSTROOM_OFFLINE_SWITCH_STAGE=" + stage + b"\n"),
                (stage.decode("ascii"), None),
            )
        stderr = (b"POSTROOM_OFFLINE_SWITCH_VERIFIED_PID=123\n"
                  b"POSTROOM_OFFLINE_SWITCH_STAGE=identity\r\n"
                  b"POSTROOM_OFFLINE_SWITCH_VERIFIED_PID=42\n"
                  b"POSTROOM_OFFLINE_SWITCH_STAGE=offline_edit_a_focus\n"
                  b"POSTROOM_OFFLINE_SWITCH_STAGE=offline_edit_a\n"
                  b"prefix POSTROOM_OFFLINE_SWITCH_STAGE=quit_wait\n"
                  b"POSTROOM_OFFLINE_SWITCH_STAGE=private content\n"
                  b"POSTROOM_OFFLINE_SWITCH_STAGE=\xff\n"
                  b"POSTROOM_OFFLINE_SWITCH_STAGE=receipt")
        self.assertEqual(offline_driver_diagnostics(stderr), ("offline_edit_a_focus", 42))
        identity = b"POSTROOM_OFFLINE_SWITCH_STAGE=identity\n"
        for invalid in (
            b"POSTROOM_OFFLINE_SWITCH_VERIFIED_PID=2147483648\n",
            b"POSTROOM_OFFLINE_SWITCH_VERIFIED_PID=42 path\n",
            b"POSTROOM_OFFLINE_SWITCH_VERIFIED_PID=42",
            b"POSTROOM_OFFLINE_SWITCH_VERIFIED_PID=42\nPOSTROOM_OFFLINE_SWITCH_VERIFIED_PID=43\n",
        ):
            self.assertEqual(offline_driver_diagnostics(identity + invalid), ("identity", None))

    @patch("run_account_switch.subprocess.run")
    def test_timeout_remains_primary_even_if_installation_drain_fails(self, execute):
        execute.side_effect = subprocess.TimeoutExpired(
            ["driver", "private path"], 180, output=b"private stdout",
            stderr=(b"POSTROOM_OFFLINE_SWITCH_STAGE=identity\n"
                    b"POSTROOM_OFFLINE_SWITCH_VERIFIED_PID=42\n"
                    b"POSTROOM_OFFLINE_SWITCH_STAGE=offline_edit_a_readback\n"
                    b"private stderr\nPOSTROOM_OFFLINE_SWITCH_STAGE=quit_wait"),
        )
        with self.assertRaises(OfflineSwitchFailure) as failure:
            with switch_installations(True) as (stack, _):
                stack.callback(self.fail_drain)
                run_offline_driver(["driver"], {})
        self.assertEqual(
            str(failure.exception),
            "Offline switch timed out at offline_edit_a_readback (verified PID: 42). Server drain also failed.",
        )
        self.assertEqual(execute.call_args.kwargs["stderr"], subprocess.PIPE)

    @staticmethod
    def fail_drain():
        raise OSError("private drain detail")

    def test_drain_failure_alone_reports_its_own_stage(self):
        with self.assertRaises(OfflineSwitchFailure) as failure:
            with switch_installations(True) as (stack, identity):
                identity.pid = 42
                stack.callback(self.fail_drain)
        self.assertEqual(
            str(failure.exception), "Offline switch failed at runner_server_drain (verified PID: 42).",
        )

    @patch("run_account_switch.subprocess.run")
    def test_nonzero_driver_cannot_use_stdout_as_a_diagnostic(self, execute):
        execute.return_value = subprocess.CompletedProcess(
            [], 1, b"POSTROOM_OFFLINE_SWITCH_STAGE=receipt\n",
            b"POSTROOM_OFFLINE_SWITCH_STAGE=cut\nprivate stderr",
        )
        with self.assertRaises(OfflineSwitchFailure) as failure:
            run_offline_driver(["driver"], {})
        self.assertEqual(str(failure.exception), "Offline switch failed at cut (verified PID: unavailable).")

    def assert_postflight_failure(self, stage, receipt_updates=None, *, reject_posts=False):
        sha = "a" * 64
        receipt = dict(outcome="accountsRestoredAndQuit", pid=42, executableSHA256=sha,
                       wsCutConfirmed=True, wsRestoreAcknowledged=True, wsRestoredBeforeQuit=True,
                       exactDraftFilesAfterQuit=[True, True], extra="private fixture detail")
        receipt.update(receipt_updates or {})
        stderr = StringIO()
        with TemporaryDirectory() as directory:
            root = Path(directory)
            driver = root / "driver"
            driver.touch()
            summary = root / "summary.json"
            arguments = [
                "run_account_switch.py", "run", "--archive", str(root / "package.zip"),
                "--driver", str(driver), "--summary", str(summary),
                "--confirmed-home", str(root), "--confirmed-uid", "42",
                "--confirm-disposable-arm64-vm", "--source-sha", "b" * 40,
                "--expected-archive-sha256", sha, "--expected-executable-sha256", sha,
                "--expected-driver-sha256", sha,
            ]

            def execute(command, **options):
                if command[0] == "/usr/bin/ditto":
                    (command[-1] / "Postroom.app").mkdir()
                elif command[1] == "--account-switch":
                    if reject_posts:
                        target = urlsplit(options["env"]["MM_TEST_SWITCH_B"])
                        connection = HTTPConnection(target.hostname, target.port, timeout=2)
                        try:
                            connection.request("POST", "/api/v4/posts", b"{}")
                            self.assertEqual(connection.getresponse().status, 403)
                        finally:
                            connection.close()
                    return subprocess.CompletedProcess(
                        [], 0, json.dumps(receipt).encode(),
                        b"POSTROOM_OFFLINE_SWITCH_STAGE=identity\nPOSTROOM_OFFLINE_SWITCH_VERIFIED_PID=42\n"
                        b"POSTROOM_OFFLINE_SWITCH_STAGE=receipt\nprivate stderr\n",
                    )
                return subprocess.CompletedProcess([], 0)

            with patch.dict("os.environ", {"POSTROOM_OFFLINE_SWITCH": "1", "GITHUB_ACTIONS": "true",
                                         "RUNNER_ENVIRONMENT": "github-hosted", "RUNNER_OS": "macOS",
                                         "RUNNER_ARCH": "ARM64"}), patch.object(sys, "argv", arguments), \
                    patch("run_account_switch.os.umask"), patch("run_account_switch.preflight"), \
                    patch("run_account_switch.verified_executable"), patch("run_account_switch.sha256", return_value=sha), \
                    patch("run_account_switch.subprocess.run", side_effect=execute), redirect_stderr(stderr), \
                    self.assertRaises(SystemExit) as failure:
                main()
            self.assertEqual(failure.exception.code, 1)
            self.assertFalse(summary.exists())
        header = f"Offline switch failed at {stage} (verified PID: 42)."
        if stage == "runner_server_evidence":
            line = stderr.getvalue()
            self.assertTrue(line.startswith(header + " Fixture checks: "))
            self.assertNotIn("private", line)
            checks = json.loads(line.removeprefix(header + " Fixture checks: ").removesuffix(".\n"))
            self.assertEqual(set(checks), {"A", "B", "webSocketA"})
            for name in ("A", "B"):
                self.assertTrue(checks[name]["listenerDrained"])
                self.assertTrue(checks[name]["postHistoryUnchanged"])
                self.assertTrue(all(type(value) in (bool, int) for value in checks[name].values()))
            self.assertTrue(checks["A"]["zeroClientPostsConfirmed"])
            self.assertEqual(checks["B"]["zeroClientPostsConfirmed"], not reject_posts)
            self.assertEqual(checks["B"]["postHeaderAttempts"], 2 if reject_posts else 1)
            self.assertEqual(checks["B"]["unexpectedPostAttempts"], int(reject_posts))
            self.assertFalse(checks["webSocketA"]["restoredSocketPong"])
        else:
            self.assertEqual(stderr.getvalue(), header + "\n")

    def test_incomplete_receipt_after_driver_success_keeps_verified_pid(self):
        self.assert_postflight_failure("runner_receipt", {"exactDraftFilesAfterQuit": [True, False]})

    def test_server_rejections_after_driver_success_keep_verified_pid(self):
        with self.subTest("post attempts"):
            self.assert_postflight_failure("runner_server_evidence", reject_posts=True)
        with self.subTest("missing Pong"):
            self.assert_postflight_failure("runner_server_evidence")


if __name__ == "__main__":
    unittest.main()
