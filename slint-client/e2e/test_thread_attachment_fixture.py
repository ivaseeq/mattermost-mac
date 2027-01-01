"""Synthetic checks of the attachment receipt and loopback contract."""

from contextlib import contextmanager
import http.client
import json
from threading import Thread
import unittest
from urllib.parse import urlencode

from run_thread_attachment import PROOF, RunFailed, validate_receipt
from thread_attachment_fixture import AttachmentServer, attachment_clock_ns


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
