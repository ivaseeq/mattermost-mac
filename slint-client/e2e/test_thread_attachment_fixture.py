"""Synthetic checks of the attachment receipt and loopback contract."""

from contextlib import contextmanager
import http.client
import json
import os
from threading import Thread
import tempfile
from types import SimpleNamespace
import unittest
from pathlib import Path
from unittest.mock import patch
from urllib.parse import urlencode

from draft_exit_fixture import Handler
from run_daily_ax import DailyFailure, driver_diagnostics
from run_thread_attachment import HERE, PROOF, STAGES, RunFailed, prepare, run, validate_receipt
from thread_attachment_fixture import AttachmentHandler, AttachmentServer, attachment_clock_ns


@contextmanager
def fixture():
    server = AttachmentServer()
    thread = Thread(target=server.serve_forever)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        thread.join()
        server.drain()


def send(server, route, body, content_type="application/json", token=None):
    connection = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=3)
    try:
        connection.request("POST", route, body=body, headers={
            "Authorization": f"Bearer {token or server.fixture.token_a}",
            "Content-Type": content_type,
        })
        result = connection.getresponse()
        result.read()
        return result.status
    finally:
        connection.close()


def upload(server, payload=None):
    f = server.fixture
    route = "/api/v4/files?" + urlencode({"filename": f.filename, "channel_id": f.channel})
    return send(server, route, f.payload if payload is None else payload, "application/octet-stream")


def submit(server, **overrides):
    f = server.fixture
    body = dict(channel_id=f.channel, root_id=f.root, message=f.reply_text,
                file_ids=[f.file_id], pending_post_id="synthetic-pending")
    return send(server, "/api/v4/posts", json.dumps(body | overrides))


def arm(server):
    return send(server, "/__daily/arm", b"", token=server.fixture.arm_token)


class AttachmentCases(unittest.TestCase):
    def test_attachment_panel_stages_are_allowlisted_without_details(self):
        prefix = b"POSTROOM_DAILY_STAGE="
        for stage in (b"attachment_panel_press", b"attachment_panel", b"attachment_panel_open_disabled",
                      b"attachment_directory", b"attachment_directory_field", b"attachment_directory_confirm",
                      b"attachment_selection", b"attachment_open_disabled", b"attachment_open_press"):
            self.assertEqual(driver_diagnostics(prefix + stage + b"\n" + prefix + stage + b" private\n", STAGES),
                             (stage.decode(), None))

    def test_attachment_panel_discovers_open_before_checking_whether_it_can_press(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Driver.swift"
            prepare(path)
            source = path.read_text(encoding="utf-8")
        discovery = source[source.index('stage("attachment_panel")'):source.index("func requirePanelFocus")]
        self.assertIn('let open = try button("Open", in: pane)', discovery)
        self.assertIn('let cancel = try button("Cancel", in: pane)', discovery)
        self.assertIn("isAction(cancel)", discovery)
        self.assertNotIn("isAction(open)", discovery)
        self.assertNotIn("== .actionable", discovery)
        open_press = source[source.index("func exactSelection"):source.index('stage("attachment_send")')]
        self.assertIn("guard try exactSelection()", open_press)
        self.assertIn("openState(current) == .actionable", open_press)
        self.assertIn("CFEqual(current, open)", open_press)

    def test_driver_receives_live_canonical_fixture_file_beside_scenario(self):
        observed = []
        hosted = {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
                  "RUNNER_OS": "macOS", "RUNNER_ARCH": "ARM64"}
        args = SimpleNamespace(driver=HERE, app=HERE, confirmed_home=HERE, confirmed_uid=os.getuid(),
                               expected_executable_sha256="b" * 64, expected_driver_sha256="c" * 64)

        def fake_driver(command, env, *, stages):
            attachment = Path(env["MM_TEST_ATTACHMENT_FILE"])
            scenario = command[2]
            self.assertEqual(attachment, attachment.resolve(strict=True))
            self.assertEqual(attachment.parent, scenario.parent)
            self.assertEqual(attachment.parent.stat().st_mode & 0o777, 0o700)
            self.assertTrue(attachment.is_file())
            self.assertTrue(attachment.read_bytes())
            observed.append(attachment)
            raise DailyFailure("Synthetic driver stopped before the chooser.")

        with patch.dict(os.environ, hosted), \
                patch("run_thread_attachment.preflight"), patch("run_thread_attachment.verified_executable"), \
                patch("run_thread_attachment.run_driver", side_effect=fake_driver), \
                self.assertRaisesRegex(DailyFailure, "Synthetic driver stopped"):
            run(args)
        self.assertEqual(len(observed), 1)
        self.assertFalse(observed[0].exists())

    def test_only_exact_author_history_with_completed_seed_response_is_observed(self):
        def history(server, channel, token):
            connection = http.client.HTTPConnection("127.0.0.1", server.server_port, timeout=3)
            try:
                connection.request("GET", f"/api/v4/channels/{channel}/posts?collapsedThreads=true",
                                   headers={"Authorization": f"Bearer {token}"})
                response = connection.getresponse()
                self.assertEqual(response.status, 200)
                return json.loads(response.read())
            finally:
                connection.close()

        with fixture() as server:
            f = server.fixture
            history(server, f.channel, f.token_b)
            history(server, f.alternate, f.token_a)
            self.assertFalse(server.history_checks()["authorChannelHistoryGET"])
            with patch.object(Handler, "reply", side_effect=BrokenPipeError("private")):
                with self.assertRaises(http.client.RemoteDisconnected):
                    history(server, f.channel, f.token_a)
            self.assertTrue(server.history_checks()["authorChannelHistoryGET"])
            self.assertFalse(server.history_checks()["authorChannelHistory200WrittenWithSeed"])
            original = AttachmentHandler.reply

            def without_seed(handler, status, data, token=None):
                return original(handler, status, {"order": [], "posts": {}}, token)

            with patch.object(AttachmentHandler, "reply", without_seed):
                self.assertEqual(history(server, f.channel, f.token_a)["order"], [])
            self.assertFalse(server.history_checks()["authorChannelHistory200WrittenWithSeed"])
            self.assertIn(f.root, history(server, f.channel, f.token_a)["order"])
        self.assertEqual(server.history_checks(), {
            "authorChannelHistoryGET": True, "authorChannelHistory200WrittenWithSeed": True,
            "listenerDrained": True,
        })

    def test_attachment_history_stages_are_fixed_and_preserve_the_existing_wait(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "Driver.swift"
            prepare(path)
            source = path.read_text(encoding="utf-8")
        self.assertEqual(source.count('try await ui.wait("seeded channel history")'), 1)
        self.assertIn("ui.reportAttachmentHistoryFailure(channel: scenario.channel)\n            throw error", source)
        self.assertLess(source.index("attachment_peer_root_read"), source.index("let roots = try await peer.posts"))
        self.assertLess(source.index("attachment_fixture_file"), source.index("guard let path = verifiedThreadAttachmentFile"))
        for stage in (b"attachment_history_channel_unconfirmed", b"attachment_history_post_unconfirmed",
                      b"attachment_peer_root_read", b"attachment_fixture_file"):
            marker = b"POSTROOM_DAILY_STAGE="
            self.assertEqual(driver_diagnostics(marker + stage + b"\n" + marker + stage + b" private\n", STAGES),
                             (stage.decode(), None))

    def test_exact_reply_and_independent_peer_bytes(self):
        with fixture() as server:
            self.assertEqual(upload(server), 201)
            self.assertEqual(arm(server), 204)
            press_started_ns = attachment_clock_ns()
            self.assertEqual(submit(server), 201)
            server.verify_peer_read()
        server.verify_attempts()
        server.verify_press_order(press_started_ns)

    def test_exact_reply_after_arm_but_before_press_is_not_credited(self):
        with fixture() as server:
            self.assertEqual(upload(server), 201)
            self.assertEqual(arm(server), 204)
            self.assertEqual(submit(server), 201)
            press_started_ns = attachment_clock_ns()
            server.verify_peer_read()
        server.verify_attempts()
        with self.assertRaisesRegex(ValueError, "strictly after AXPress"):
            server.verify_press_order(press_started_ns)
        with self.assertRaises(ValueError):
            server.verify_press_order(server.fixture.first_reply_post_ns)

    def test_duplicate_attempts_fail_post_drain(self):
        for repeat in (upload, submit):
            with self.subTest(operation=repeat.__name__), fixture() as server:
                self.assertEqual(upload(server), 201)
                self.assertEqual(arm(server), 204)
                self.assertEqual(submit(server), 201)
                self.assertEqual(repeat(server), 403)
                server.verify_peer_read()
            with self.assertRaises(ValueError):
                server.verify_attempts()

    def test_wrong_root_file_id_and_early_reply_are_rejected(self):
        for override in ({"root_id": ""}, {"root_id": "wrong"}, {"file_ids": ["wrong"]}):
            with self.subTest(override=override), fixture() as server:
                self.assertEqual(upload(server), 201)
                self.assertEqual(arm(server), 204)
                self.assertEqual(submit(server, **override), 403)
                self.assertIsNone(server.fixture.answer)
        with fixture() as server:
            self.assertEqual(submit(server), 403)
            self.assertEqual(upload(server), 403)
            self.assertIsNone(server.fixture.upload)

    def test_wrong_upload_bytes_are_rejected(self):
        with fixture() as server:
            self.assertEqual(upload(server, b"?" * len(server.fixture.payload)), 403)
            self.assertEqual(submit(server), 403)

    def test_exact_reply_after_upload_but_before_arm_disqualifies_run(self):
        with fixture() as server:
            self.assertEqual(upload(server), 201)
            self.assertEqual(submit(server), 403)
            self.assertEqual(server.fixture.early_posts, 1)
            self.assertEqual(arm(server), 403)
            self.assertEqual(submit(server), 403)
            self.assertIsNone(server.fixture.answer)
        with self.assertRaises(ValueError):
            server.verify_attempts()

    def test_repeated_arm_disqualifies_run(self):
        with fixture() as server:
            self.assertEqual(upload(server), 201)
            self.assertEqual(arm(server), 204)
            self.assertEqual(arm(server), 403)
            self.assertEqual(submit(server), 201)
        with self.assertRaises(ValueError):
            server.verify_attempts()

    def test_receipt_requires_verified_pid_and_both_draft_checks(self):
        digest = "a" * 64
        proof = dict(PROOF, pid=42, executableSHA256=digest)
        evidence = dict(proof, pressStartedNs=150)
        self.assertEqual(validate_receipt(json.dumps(evidence), digest, 42, 100, 200), (proof, 150))
        with self.assertRaises(RunFailed):
            validate_receipt(json.dumps(proof), digest, 42, 100, 200)
        for override in ({"pid": 41}, {"channelDraftVisible": False}, {"channelDraftOnDisk": 1},
                         {"pressStartedNs": True}, {"pressStartedNs": 99}, {"pressStartedNs": 201}):
            with self.subTest(override=override), self.assertRaises(RunFailed):
                validate_receipt(json.dumps(evidence | override), digest, 42, 100, 200)
