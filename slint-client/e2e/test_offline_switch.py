import json
from contextlib import contextmanager
from http.client import HTTPConnection, RemoteDisconnected
import socket
import time
import unittest
from unittest.mock import patch

from draft_exit_fixture import Handler
from run_account_switch import (
    RunFailed, installation, offline_driver_proof, post_checks, post_control, snapshot, twin_installations, zero_posts,
)


def request(server, path, method="GET"):
    connection = HTTPConnection("127.0.0.1", server.server_port, timeout=5)
    try:
        connection.request(method, path, headers={"Authorization": f"Bearer {server.fixture.token_a}"})
        reply = connection.getresponse()
        data = reply.read()
        return reply.status, json.loads(data) if data else None
    finally:
        connection.close()


def client_frame(connection, opcode, data):
    mask = b"mask"
    connection.sendall(bytes([128 | opcode, 128 | len(data)]) + mask +
                       bytes(byte ^ mask[index % 4] for index, byte in enumerate(data)))


def read_frame(reader):
    opcode, size = reader.read(2)
    return opcode & 15, reader.read(size)


@contextmanager
def websocket(server, expected=101):
    with socket.create_connection(("127.0.0.1", server.server_port), timeout=5) as connection:
        connection.sendall((
            "GET /api/v4/websocket HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n"
            "Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
            "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
            f"Authorization: Bearer {server.fixture.token_a}\r\n\r\n"
        ).encode())
        with connection.makefile("rb") as reader:
            status = int(reader.readline().split()[1])
            if status != expected:
                raise AssertionError(f"WebSocket upgrade returned {status}, expected {expected}")
            for line in iter(reader.readline, b"\r\n"):
                if not line:
                    raise EOFError
            yield connection, reader


def authenticate(server, connection, reader):
    payload = json.dumps({"seq": 1, "action": "authentication_challenge",
                          "data": {"token": server.fixture.token_a}}).encode()
    client_frame(connection, 1, payload)
    opcode, reply = read_frame(reader)
    if opcode != 1 or json.loads(reply) != {"seq_reply": 1, "status": "OK"}:
        raise AssertionError("WebSocket auth not accepted")
    opcode, challenge = read_frame(reader)
    if opcode != 9:
        raise AssertionError("WebSocket Ping was not sent")
    return challenge


def wait_live(server, field):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        status, evidence = request(server, "/__switch/status")
        if status == 200 and evidence[field] is True:
            return
        time.sleep(0.01)
    raise AssertionError("WebSocket readiness missing")


class OfflineSwitchFixtureTest(unittest.TestCase):
    def test_driver_receipt_requires_pre_quit_recovery_and_both_drafts(self):
        proof = dict(outcome="accountsRestoredAndQuit", pid=42, executableSHA256="a" * 64,
                     wsCutConfirmed=True, wsRestoreAcknowledged=True, wsRestoredBeforeQuit=True,
                     exactDraftFilesAfterQuit=[True, True], extra="discarded")
        self.assertNotIn("extra", offline_driver_proof(proof))
        for invalid in ({"wsRestoredBeforeQuit": False}, {"exactDraftFilesAfterQuit": [True, 1]},
                        {"wsCutConfirmed": 1}, {"exactDraftFilesAfterQuit": [True, False]}):
            with self.assertRaises(RunFailed):
                offline_driver_proof(proof | invalid)

    def test_cut_rejects_reconnect_preserves_rest_and_restore_requires_new_pong(self):
        a, b = twin_installations()
        with installation(a, offline=True) as left, installation(b, track_post_headers=True) as right:
            for server in (left, right):
                post_control(server)
            baselines = [snapshot(server) for server in (left, right)]
            self.assertEqual(request(left, "/__switch/restore", "POST")[0], 409)
            with websocket(left) as (connection, reader):
                challenge = authenticate(left, connection, reader)
                self.assertEqual(request(left, "/__switch/cut", "POST")[0], 409)
                client_frame(connection, 10, b"not-the-challenge")
                self.assertEqual(request(left, "/__switch/cut", "POST")[0], 409)
                client_frame(connection, 10, challenge)
                wait_live(left, "liveWebSocket")
                self.assertEqual(request(left, "/__switch/cut", "POST"), (204, None))
                self.assertEqual(reader.read(1), b"")
            with websocket(left, 503):
                pass
            self.assertEqual(request(left, "/__switch/status"), (
                200, {"liveWebSocket": False, "restoredWebSocket": False},
            ))
            self.assertEqual(request(left, "/api/v4/users/me"), (200, a.author))
            self.assertEqual(request(right, "/api/v4/users/me"), (200, b.author))
            self.assertEqual(request(right, "/__switch/restore", "POST")[0], 404)
            self.assertEqual(request(left, "/__switch/restore", "POST"), (204, None))
            self.assertEqual(request(left, "/__switch/restore", "POST")[0], 409)
            with websocket(left) as (connection, reader):
                challenge = authenticate(left, connection, reader)
                self.assertFalse(request(left, "/__switch/status")[1]["restoredWebSocket"])
                client_frame(connection, 10, challenge)
                wait_live(left, "restoredWebSocket")
            for server, error in ((left, BrokenPipeError), (right, ConnectionResetError)):
                with patch.object(Handler, "reply", side_effect=error("synthetic disconnect")):
                    with self.assertRaises(RemoteDisconnected):
                        request(server, "/api/v4/users/me/channels")
        self.assertTrue(left.outage.evidence())
        self.assertEqual([zero_posts(server, baseline) for server, baseline in zip((left, right), baselines)], [0, 0])
        self.assertEqual([post_checks(server, baseline)["cancelledClientGetResponses"]
                          for server, baseline in zip((left, right), baselines)], [1, 1])

    def test_incomplete_or_body_bearing_get_cannot_clear_post_observation(self):
        _, b = twin_installations()
        with installation(b, track_post_headers=True) as server:
            post_control(server)
            baseline = snapshot(server)
            with patch.object(Handler, "reply", side_effect=BrokenPipeError("synthetic disconnect")) as reply:
                for headers_end in ("", "Content-Length: 1\r\n\r\n"):
                    with socket.create_connection(("127.0.0.1", server.server_port), timeout=5) as client:
                        client.sendall(("GET /api/v4/users/me HTTP/1.1\r\n"
                                        f"Authorization: Bearer {b.token_a}\r\n" + headers_end).encode())
                        client.shutdown(socket.SHUT_WR)
                        self.assertEqual(client.recv(256), b"")
                self.assertEqual(reply.call_count, 1)
        checks = post_checks(server, baseline)
        self.assertTrue(checks["listenerDrained"])
        self.assertEqual(checks["incompleteRequestHeaders"], 1)
        self.assertEqual(checks["handlerErrors"], 1)
        self.assertEqual(checks["cancelledClientGetResponses"], 0)
        self.assertFalse(checks["zeroClientPostsConfirmed"])

    def test_restore_control_alone_is_not_recovery_evidence(self):
        a, _ = twin_installations()
        with installation(a, offline=True) as left:
            with websocket(left) as (connection, reader):
                challenge = authenticate(left, connection, reader)
                client_frame(connection, 10, challenge)
                wait_live(left, "liveWebSocket")
                self.assertEqual(request(left, "/__switch/cut", "POST"), (204, None))
            self.assertEqual(request(left, "/__switch/restore", "POST"), (204, None))
        self.assertFalse(left.outage.evidence())

    def test_standard_fixture_has_no_outage_control(self):
        a, _ = twin_installations()
        with installation(a) as server:
            self.assertEqual(request(server, "/__switch/cut", "POST")[0], 404)
            self.assertIsNone(server.outage)


if __name__ == "__main__":
    unittest.main()
