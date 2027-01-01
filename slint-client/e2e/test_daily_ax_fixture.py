import json
from http.client import HTTPConnection, RemoteDisconnected
import socket
from threading import Event, Thread
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from daily_ax_fixture import DailyEvidenceError, DailyServer
from draft_exit_fixture import Handler
from run_daily_ax import validate_receipt
from run_draft_exit import RunFailed


class DailyEvidenceReasonsTest(unittest.TestCase):
    def test_each_gate_has_a_fixed_reason_and_the_success_criteria_are_unchanged(self):
        checks = {
            "listenerDrained": True, "partialRequestLines": 0, "incompleteRequestHeaders": 0,
            "httpParseOrTimeouts": 0, "handlerErrors": 0, "webSocketReadOrProtocolErrors": 0,
            "armed": True, "armAttempts": 1, "earlyMessagePostAttempts": 0,
            "clientMessagePostAttempts": 1, "peerMessagePostAttempts": 1,
            "unknownMessagePostAttempts": 0, "rootStored": True, "replyStored": True,
            "peerReplyEventEmitted": True, "clientReadReplyFromREST": True,
        }
        server = SimpleNamespace(fixture_checks=lambda: checks,
                                 observation_errors=DailyServer.observation_errors)
        self.assertEqual(DailyServer.evidence(server), {
            "sendArmedExactlyOnce": True, "clientMessagePostAttempts": 1, "peerMessagePostAttempts": 1,
            "exactReplyRoot": True, "peerReplyEventEmitted": True, "clientReadReplyFromREST": True,
        })
        for name, expected in checks.items():
            invalid_values = (False,) if expected is True else (1,) if expected == 0 else (0, 2)
            for value in invalid_values:
                with self.subTest(name=name, value=value):
                    server.fixture_checks = lambda: checks | {name: value}
                    with self.assertRaises(DailyEvidenceError) as failure:
                        DailyServer.evidence(server)
                    self.assertEqual(failure.exception.failed_checks, (name,))

        server.fixture_checks = lambda: checks | {
            "clientMessagePostAttempts": 2, "peerMessagePostAttempts": 0,
            "unknownMessagePostAttempts": 1, "clientReadReplyFromREST": False,
        }
        with self.assertRaises(DailyEvidenceError) as failure:
            DailyServer.evidence(server)
        self.assertEqual(failure.exception.failed_checks, (
            "clientMessagePostAttempts", "peerMessagePostAttempts",
            "unknownMessagePostAttempts", "clientReadReplyFromREST",
        ))


class DailyFixtureTest(unittest.TestCase):
    def setUp(self):
        self.server = DailyServer()
        self.fixture = self.server.fixture
        self.worker = Thread(target=self.server.serve_forever)
        self.worker.start()
        self.addCleanup(self.finish)

    def finish(self):
        if not self.server.drained:
            self.server.shutdown()
            self.worker.join()
            self.server.drain()

    def request(self, token, path, body=None, *, method=None):
        connection = HTTPConnection("127.0.0.1", self.server.server_port, timeout=3)
        try:
            headers = {"Authorization": f"Bearer {token}"}
            if body is not None:
                headers["Content-Type"] = "application/json"
            connection.request(method or ("POST" if body is not None else "GET"),
                               path if path.startswith("/") else "/api/v4/" + path,
                               json.dumps(body) if body is not None else None, headers)
            reply = connection.getresponse()
            return reply.status, None if reply.status == 204 else json.load(reply)
        finally:
            connection.close()

    def arm(self):
        return self.request(self.fixture.arm_token, "/__daily/arm", method="POST")

    def send(self, message=None):
        return self.request(self.fixture.token_a, "posts", {
            "channel_id": self.fixture.channel,
            "message": self.fixture.sent_text if message is None else message, "pending_post_id": "test-pending",
        })

    def reply(self, root):
        return self.request(self.fixture.token_b, "posts", {
            "channel_id": self.fixture.channel, "root_id": root, "message": self.fixture.reply_text,
        })

    def test_exact_send_reply_and_real_websocket_invalidation(self):
        fixture = self.fixture
        author_status, author = self.request(fixture.token_a, "users/me")
        peer_status, peer = self.request(fixture.token_b, "users/me")
        self.assertEqual((author_status, peer_status), (200, 200))
        self.assertEqual(author, fixture.author)
        self.assertEqual(peer, fixture.peer)
        self.assertNotEqual(author["id"], peer["id"])
        with socket.create_connection(("127.0.0.1", self.server.server_port), timeout=3) as client:
            client.sendall((
                "GET /api/v4/websocket HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n"
                "Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
                "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
                f"Authorization: Bearer {fixture.token_a}\r\n\r\n"
            ).encode())
            with client.makefile("rb") as stream:
                self.assertIn(b"101", stream.readline())
                headers = {}
                for line in iter(stream.readline, b"\r\n"):
                    self.assertTrue(line)
                    key, value = line.decode().split(":", 1)
                    headers[key] = value.strip()
                self.assertEqual(headers["Sec-WebSocket-Accept"], "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
                frame = json.dumps({"seq": 1, "action": "authentication_challenge",
                                    "data": {"token": fixture.token_a}}).encode()
                self.assertLess(len(frame), 126)
                mask = b"mask"
                client.sendall(bytes([0x81, 128 | len(frame)]) + mask +
                               bytes(byte ^ mask[index % 4] for index, byte in enumerate(frame)))

                def event():
                    opcode, size = stream.read(2)
                    self.assertEqual(opcode, 0x81)
                    if size == 126:
                        size = int.from_bytes(stream.read(2), "big")
                    return json.loads(stream.read(size))

                self.assertEqual(event(), {"seq_reply": 1, "status": "OK"})
                _, before = self.request(fixture.token_b, f"channels/{fixture.channel}/posts")
                self.assertNotIn(fixture.return_probe, [row["message"] for row in before["posts"].values()])
                self.assertEqual(self.arm(), (204, None))
                status, root = self.send()
                self.assertEqual(status, 201)
                _, history = self.request(fixture.token_b, f"channels/{fixture.channel}/posts")
                self.assertEqual(history["posts"][root["id"]]["user_id"], fixture.author["id"])
                status, answer = self.reply(root["id"])
                self.assertEqual(status, 201)
                envelope = event()
                self.assertEqual(envelope["event"], "posted")
                self.assertEqual(json.loads(envelope["data"]["post"]), answer)
                with patch.object(Handler, "reply", side_effect=BrokenPipeError("synthetic disconnect")):
                    with self.assertRaises(RemoteDisconnected):
                        self.request(fixture.token_a, f"posts/{root['id']}/thread")
                self.assertFalse(fixture.answer_read_by_a)
                for token in (fixture.token_a, fixture.token_b):
                    status, thread = self.request(token, f"posts/{root['id']}/thread")
                    self.assertEqual(status, 200)
                    self.assertEqual(thread["posts"][answer["id"]]["root_id"], root["id"])
                    self.assertEqual(thread["posts"][answer["id"]]["user_id"], fixture.peer["id"])
        self.assertEqual(self.request(fixture.token_a, "users/logout", method="POST")[0], 200)
        with patch.object(Handler, "reply", side_effect=ConnectionResetError("synthetic disconnect")):
            with self.assertRaises(RemoteDisconnected):
                self.request(fixture.token_a, f"channels/{fixture.channel}/posts")
        self.finish()
        self.assertEqual(self.server.connections["cancelledClientGetResponses"], 2)
        self.assertEqual(self.server.connections["logoutResponses"], 1)
        self.assertTrue(self.server.evidence()["sendArmedExactlyOnce"])
        self.assertEqual(self.server.evidence()["clientMessagePostAttempts"], 1)
        self.assertEqual(self.server.evidence()["peerMessagePostAttempts"], 1)

    def test_duplicate_send_already_queued_at_drain_is_counted(self):
        fixture = self.fixture
        self.assertEqual(self.arm()[0], 204)
        self.assertEqual(self.send()[0], 201)
        self.server.shutdown()
        self.worker.join()
        with socket.create_connection(("127.0.0.1", self.server.server_port), timeout=3) as client:
            body = json.dumps({"channel_id": fixture.channel, "message": fixture.sent_text,
                               "pending_post_id": "test-pending"}).encode()
            client.sendall((f"POST /api/v4/posts HTTP/1.0\r\nAuthorization: Bearer {fixture.token_a}\r\n"
                            f"Content-Length: {len(body)}\r\n\r\n").encode() + body)
            self.server.drain()
            self.assertIn(b"403", client.recv(256))
        self.assertEqual(fixture.counts, {"a": 2})
        self.assertEqual(sum(row["message"] == fixture.sent_text for row in fixture.posts.values()), 1)
        with self.assertRaises(ValueError):
            self.server.evidence()

    def test_wrong_root_and_duplicate_peer_attempts_do_not_pass(self):
        self.assertEqual(self.arm()[0], 204)
        status, root = self.send()
        self.assertEqual(status, 201)
        self.assertEqual(self.reply(self.fixture.root)[0], 403)
        self.assertEqual(self.reply(root["id"])[0], 201)
        self.assertEqual(self.reply(root["id"])[0], 403)
        self.finish()
        self.assertEqual(self.fixture.counts, {"a": 1, "b": 3})
        self.assertEqual(sum(row["root_id"] == root["id"] for row in self.fixture.posts.values()), 1)
        with self.assertRaises(ValueError):
            self.server.evidence()

    def test_incomplete_early_post_blocks_arm_before_body_arrives(self):
        fixture = self.fixture
        recorded = Event()
        original = fixture.observe_post

        def observe(actor):
            decision = original(actor)
            recorded.set()
            return decision

        body = json.dumps({"channel_id": fixture.channel, "message": fixture.return_probe,
                           "pending_post_id": "queued-return"}).encode()
        with patch.object(fixture, "observe_post", side_effect=observe):
            with socket.create_connection(("127.0.0.1", self.server.server_port), timeout=3) as client:
                client.sendall((f"POST /api/v4/posts HTTP/1.0\r\nAuthorization: Bearer {fixture.token_a}\r\n"
                                f"Content-Length: {len(body)}\r\n\r\n").encode())
                self.assertTrue(recorded.wait(2))
                self.assertEqual(self.arm()[0], 403)
                client.sendall(body)
                with client.makefile("rb") as stream:
                    self.assertIn(b"403", stream.readline())
        self.finish()
        self.assertEqual(fixture.counts, {"a": 1})
        self.assertIsNone(fixture.sent)
        with self.assertRaises(DailyEvidenceError) as failure:
            self.server.evidence()
        self.assertEqual(failure.exception.checks["earlyMessagePostAttempts"], 1)
        self.assertFalse(failure.exception.checks["armed"])

    def test_partial_request_line_is_still_incomplete_after_drain(self):
        with socket.create_connection(("127.0.0.1", self.server.server_port), timeout=3) as client:
            client.sendall(b"POST /api/v4/po")
            client.shutdown(socket.SHUT_WR)
        self.finish()
        with self.assertRaises(DailyEvidenceError) as failure:
            self.server.evidence()
        self.assertEqual(failure.exception.checks["partialRequestLines"], 1)
        self.assertTrue(failure.exception.checks["listenerDrained"])

    def test_only_a_complete_bodyless_client_get_can_cancel_its_response(self):
        def disconnected(method, path, headers_end):
            with socket.create_connection(("127.0.0.1", self.server.server_port), timeout=3) as client:
                client.sendall((f"{method} {path} HTTP/1.1\r\n"
                                f"Authorization: Bearer {self.fixture.token_a}\r\n" + headers_end).encode())
                client.shutdown(socket.SHUT_WR)
                self.assertEqual(client.recv(256), b"")

        with patch.object(Handler, "reply", side_effect=BrokenPipeError("synthetic disconnect")) as reply:
            for headers_end in ("", "\r\n", "\r\n", ""):
                disconnected("GET", "/api/v4/users/me", headers_end)
            self.assertEqual(reply.call_count, 2)
            disconnected("GET", "/api/v4/users/me", "Content-Length: 1\r\n\r\n")
            disconnected("POST", "/api/v4/posts", "")
            self.assertEqual(reply.call_count, 3)
        self.finish()
        with self.assertRaises(DailyEvidenceError) as failure:
            self.server.evidence()
        checks = failure.exception.checks
        self.assertTrue(checks["listenerDrained"])
        self.assertEqual(checks["cancelledClientGetResponses"], 2)
        self.assertEqual(checks["incompleteRequestHeaders"], 3)
        self.assertEqual(checks["handlerErrors"], 1)
        self.assertFalse(checks["clientReadReplyFromREST"])

    def test_delayed_return_after_arm_never_substitutes_for_send(self):
        fixture = self.fixture
        self.assertEqual(self.arm()[0], 204)
        self.assertEqual(self.send(fixture.return_probe + "\n")[0], 403)
        self.assertIsNone(fixture.sent)
        self.assertEqual(self.send()[0], 201)
        self.assertEqual(self.arm()[0], 403)
        self.finish()
        self.assertEqual(fixture.counts, {"a": 2})
        self.assertEqual(fixture.arm_attempts, 2)
        with self.assertRaises(ValueError):
            self.server.evidence()

    def test_receipt_requires_ax_observation_and_exact_counts(self):
        proof = dict(scenario="daily-ax-only", executableSHA256="a"*64, pid=42,
                     returnInsertedLineBreakWithoutPosting=True, channelPosts=1,
                     peerRepliesAtExactRoot=1, replyVisibleInThread=True, signedOut=True)
        self.assertEqual(validate_receipt(proof, "a"*64), proof)
        for invalid in ({"replyVisibleInThread": False}, {"peerRepliesAtExactRoot": True}, {"channelPosts": 2}):
            with self.assertRaises(RunFailed):
                validate_receipt(proof | invalid, "a"*64)


if __name__ == "__main__":
    unittest.main()
