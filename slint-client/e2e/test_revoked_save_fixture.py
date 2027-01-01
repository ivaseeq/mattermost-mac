"""Loopback and output checks for revoked Save. No application or AX launch."""

import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from http.client import HTTPConnection
import json
from pathlib import Path
import socket
import tempfile
from threading import Event, Thread
import unittest

from revoked_save_fixture import RevokedSaveServer
from run_draft_exit import RunFailed
from run_revoked_save import prepare, request, revoke_during_save, validate_receipt, verify_output, wait_for


def send_frame(stream, opcode, body):
    mask = b"\x10\x20\x30\x40"
    assert len(body) < 126
    data = bytes(value ^ mask[index % 4] for index, value in enumerate(body))
    stream.sendall(bytes([0x80 | opcode, 0x80 | len(body)]) + mask + data)


def read_exact(stream, size):
    data = bytearray()
    while len(data) < size:
        chunk = stream.read(size - len(data))
        if not chunk:
            raise EOFError
        data.extend(chunk)
    return bytes(data)


def read_frame(stream):
    flags, size = read_exact(stream, 2)
    assert size < 126
    return flags & 15, read_exact(stream, size)


@contextmanager
def connected(server, answer_ping=True):
    token = server.fixture.token_a
    with socket.create_connection(("127.0.0.1", server.server_port), timeout=5) as peer:
        key = base64.b64encode(bytes(16)).decode()
        peer.sendall((
            "GET /api/v4/websocket HTTP/1.1\r\nHost: 127.0.0.1\r\n"
            "Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n"
            f"Sec-WebSocket-Key: {key}\r\nAuthorization: Bearer {token}\r\n\r\n"
        ).encode())
        with peer.makefile("rb", buffering=0) as source:
            assert b"101" in source.readline()
            while (line := source.readline()) != b"\r\n":
                assert line
            send_frame(peer, 1, json.dumps({
                "seq": 1, "action": "authentication_challenge", "data": {"token": token},
            }).encode())
            opcode, payload = read_frame(source)
            assert opcode == 1 and json.loads(payload) == {"seq_reply": 1, "status": "OK"}
            opcode, ping = read_frame(source)
            assert opcode == 9

            def pong():
                send_frame(peer, 10, ping)

            if answer_ping:
                pong()
            yield source, pong


class RevokedSaveTests(unittest.TestCase):
    def setUp(self):
        self.server = RevokedSaveServer()
        self.fixture = self.server.fixture
        self.worker = Thread(target=self.server.serve_forever)
        self.worker.start()
        root = self.enterContext(tempfile.TemporaryDirectory(prefix="postroom-revoked-save-unit-"))
        self.root = Path(root)
        self.stopped = Event()
        self.addCleanup(self.close_server)

    def close_server(self):
        self.stopped.set()
        if self.server.drained:
            return
        self.server.shutdown()
        self.worker.join()
        self.server.drain()

    def app_get(self, path):
        connection = HTTPConnection("127.0.0.1", self.server.server_port, timeout=3)
        try:
            connection.request("GET", path, headers={"Authorization": f"Bearer {self.fixture.token_a}"})
            response = connection.getresponse()
            return response.status, response.read()
        finally:
            connection.close()

    def test_cut_owner_revoke_and_exact_reconnect_control(self):
        fixture = self.fixture
        member = f"/api/v4/channels/{fixture.channel}/members/{fixture.author['id']}"
        self.assertFalse(fixture.cut())
        self.assertEqual(request(self.server, "DELETE", member, fixture.token_b)[0], 403)

        with ThreadPoolExecutor(max_workers=1) as pool:
            control = pool.submit(revoke_during_save, self.server, self.root, self.stopped)
            self.addCleanup(self.stopped.set)
            try:
                with connected(self.server) as (source, _):
                    (self.root / "save-open").write_bytes(b"open\n")
                    self.assertEqual(source.read(1), b"")
                wait_for(lambda: fixture.phase == "reconnect", self.stopped, 5, "No revoked state")
                self.assertEqual(request(self.server, "DELETE", member, fixture.token_a)[0], 403)

                with connected(self.server, answer_ping=False) as (_, pong):
                    status, rooms = request(self.server, "GET", "/api/v4/users/me/channels", fixture.token_a)
                    self.assertEqual(status, 200)
                    self.assertNotIn(fixture.channel, {room["id"] for room in json.loads(rooms)})
                    self.assertFalse((self.root / "save-denied").exists())
                    pong()
                    wait_for(lambda: fixture.ponged == 2, self.stopped, 5, "No Pong from the second session")
                    self.assertFalse((self.root / "save-denied").exists())
                    self.assertEqual(self.app_get("/api/v4/users/me/channels")[0], 200)
                    control.result(timeout=5)
                    self.assertEqual((self.root / "save-denied").read_bytes(), b"denied\n")
                    self.assertEqual(fixture.generation, 2)

                self.assertEqual(self.app_get(f"/api/v4/files/{fixture.private_file}")[0], 403)
                for suffix in ("", "/info"):
                    self.assertEqual(self.app_get(f"/api/v4/posts/{fixture.private_post}{suffix}")[0], 403)
                info, payload = fixture.files[fixture.neighbor_file]
                self.assertEqual(self.app_get(f"/api/v4/files/{fixture.neighbor_file}"), (200, payload))
                self.assertEqual(self.app_get(f"/api/v4/files/{fixture.neighbor_file}/info")[0], 200)
                self.assertEqual(self.app_get(f"/api/v4/posts/{info['post_id']}/info")[0], 200)
            finally:
                self.stopped.set()

        self.server.shutdown()
        self.worker.join()
        self.server.drain()
        output = self.root / "output"
        output.mkdir()
        (output / "fixture-directory-witness.txt").write_bytes(b"Synthetic scratch witness\n")
        (output / "neighbor.txt").write_bytes(payload)
        verify_output(self.server, output)

        (output / "revoked.txt").touch()
        with self.assertRaises(RunFailed):
            verify_output(self.server, output)
        (output / "revoked.txt").unlink()
        (output / "neighbor.txt").write_bytes(b"wrong")
        with self.assertRaises(RunFailed):
            verify_output(self.server, output)
        (output / "neighbor.txt").write_bytes(payload)
        fixture.create_post(None, None)
        with self.assertRaises(RunFailed):
            verify_output(self.server, output)

    def test_receipt_requires_exact_pid_and_both_modal_acceptances(self):
        digest = "a" * 64
        proof = {"scenario": "revoked-save", "pid": 42, "executableSHA256": digest,
                 "stalePanelAccepted": True, "neighborPanelAccepted": True, "pidTerminated": True}
        self.assertEqual(validate_receipt(json.dumps(proof), digest, 42), proof)
        for change in ({"pid": 43}, {"stalePanelAccepted": False}, {"neighborPanelAccepted": 1}):
            with self.subTest(change=change), self.assertRaises(RunFailed):
                validate_receipt(json.dumps(proof | change), digest, 42)

    def test_prepare_only_writes_a_new_scratch_driver(self):
        scratch = self.root / "driver.swift"
        prepare(scratch)
        text = scratch.read_text(encoding="utf-8")
        self.assertEqual(text.count("try await ui.exerciseRevokedSave("), 1)
        with self.assertRaises(FileExistsError):
            prepare(scratch)


if __name__ == "__main__":
    unittest.main()
