import http.client
import json
from pathlib import Path
import socket
import tempfile
import threading
import unittest
from concurrent.futures import ThreadPoolExecutor
from unittest.mock import patch

from dock_quit_401_fixture import DockQuitFixture, DockQuitServer, POSTS
import dock_quit_401_fixture as dock


class DockQuitExpiryDiagnosticsTests(unittest.TestCase):
    def expiry_exchange(self, expiry_error):
        fixture = DockQuitFixture()
        fixture.phase = "ready"
        held = threading.Event()
        handling_401 = threading.Event()
        reply = dock.DockQuitHandler.reply
        wait_for_release = fixture.unblock.wait

        def wait(timeout):
            held.set()
            return wait_for_release(timeout)

        def finish_reply(handler, status, body, token=None):
            if handler.path == dock.TEAMS and status == 401:
                handling_401.set()
                if expiry_error is not None:
                    raise expiry_error
            return reply(handler, status, body, token)

        def request(server, method, route, token):
            with socket.create_connection(server.server_address, timeout=5) as peer:
                peer.sendall((f"{method} {route} HTTP/1.0\r\nAuthorization: Bearer {token}"
                              "\r\nContent-Length: 0\r\n\r\n").encode())
                response = http.client.HTTPResponse(peer)
                response.begin()
                return response.status, response.read()

        with patch.object(fixture.unblock, "wait", wait), \
                patch.object(dock.DockQuitHandler, "reply", finish_reply), DockQuitServer(fixture) as server:
            worker = threading.Thread(target=server.serve_forever)
            worker.start()
            try:
                self.assertEqual(request(server, "POST", dock.ARM, fixture.control_token), (204, b""))
                with ThreadPoolExecutor(max_workers=1) as task:
                    pending = task.submit(request, server, "GET", dock.TEAMS, fixture.expiring_token)
                    try:
                        self.assertTrue(held.wait(5))
                        status, payload = request(server, "GET", dock.STATE, fixture.control_token)
                        self.assertEqual(status, 200)
                        self.assertEqual(json.loads(payload)["phase"], "held")
                        self.assertFalse(handling_401.is_set())
                        self.assertEqual(request(server, "POST", dock.RELEASE, fixture.control_token), (204, b""))
                        if expiry_error is None:
                            status, payload = pending.result(timeout=5)
                            self.assertEqual(status, 401)
                            self.assertEqual(json.loads(payload)["status_code"], 401)
                        else:
                            with self.assertRaises(http.client.RemoteDisconnected):
                                pending.result(timeout=5)
                    finally:
                        if not pending.done():
                            fixture.stop()
                self.assertTrue(handling_401.is_set())
                status, payload = request(server, "GET", dock.STATE, fixture.control_token)
                self.assertEqual(status, 200)
                self.assertNotIn(b"private detail", payload)
                return fixture, json.loads(payload)
            finally:
                fixture.stop()
                server.shutdown()
                worker.join()

    def test_expiry_requires_completed_401_write(self):
        fixture, snapshot = self.expiry_exchange(None)
        self.assertEqual(snapshot, {"phase": "expired", "messagePostAttempts": 0, "expiryFailure": None})
        self.assertEqual(fixture.token_a, fixture.renewed_token)

    def test_expiry_report_distinguishes_closed_client_from_other_write_failures(self):
        for error, reason in ((BrokenPipeError("private detail"), "client_closed"),
                              (ConnectionResetError("private detail"), "client_closed"),
                              (OSError("private detail"), "write_error")):
            with self.subTest(reason=reason):
                fixture, snapshot = self.expiry_exchange(error)
                self.assertEqual(snapshot, {"phase": "failed", "messagePostAttempts": 0, "expiryFailure": reason})
                self.assertEqual(fixture.token_a, fixture.expiring_token)


class DockQuitPostObservationTests(unittest.TestCase):
    def test_incomplete_body_is_counted_before_the_peer_closes(self):
        fixture = DockQuitFixture()
        with DockQuitServer(fixture) as server:
            worker = threading.Thread(target=server.serve_forever)
            worker.start()
            try:
                with socket.create_connection(server.server_address, timeout=1) as app:
                    app.sendall(
                        b"POST /api/v4/posts?probe=1 HTTP/1.0\r\nContent-Length: 100\r\n\r\n{"
                    )
                    response = http.client.HTTPResponse(app)
                    response.begin()
                    self.assertEqual(response.status, 403)
                    response.read()
                    self.assertEqual(fixture.stats()["attempts"], 1)
            finally:
                server.shutdown()
                worker.join()

    def test_drains_queued_post_after_listener_stops(self):
        fixture = DockQuitFixture()
        with DockQuitServer(fixture) as server:
            self.assertTrue(server.request_drain())
            with socket.create_connection(server.server_address, timeout=1) as app:
                app.sendall(f"POST {POSTS} HTTP/1.0\r\nContent-Length: 100\r\n\r\n{{".encode())
                app.shutdown(socket.SHUT_WR)
                self.assertEqual(fixture.stats()["attempts"], 0)
                final = server.drain()
                self.assertEqual(final, {"runID": fixture.run_id, "messagePostAttempts": 1})
                self.assertEqual(fixture.stats()["attempts"], 1)

    def test_drain_waits_for_an_already_accepted_post_handler(self):
        fixture = DockQuitFixture()
        accepted, closing, release = (threading.Event() for _ in range(3))
        original_post = dock.DockQuitHandler.do_POST
        original_close = DockQuitServer.server_close

        def held_post(handler):
            accepted.set()
            release.wait(5)
            original_post(handler)

        def observed_close(server):
            closing.set()
            original_close(server)

        with patch.object(dock.DockQuitHandler, "do_POST", held_post), \
                patch.object(DockQuitServer, "server_close", observed_close), \
                DockQuitServer(fixture) as server:
            final = []
            worker = threading.Thread(target=lambda: final.append(server.drain()))
            try:
                with socket.create_connection(server.server_address, timeout=1) as app:
                    app.sendall(b"POST /api/v4/posts HTTP/1.0\r\nContent-Length: 100\r\n\r\n{")
                    # Accept on the same path used by serve_forever, without ever starting
                    # the accept loop. The live handler pauses before counting its POST.
                    server._handle_request_noblock()
                    self.assertTrue(accepted.wait(5))
                    self.assertTrue(server.request_drain())
                    worker.start()
                    self.assertTrue(closing.wait(5))
                    self.assertEqual(fixture.stats()["attempts"], 0)
                    self.assertEqual(final, [])
                    release.set()
                    response = http.client.HTTPResponse(app)
                    response.begin()
                    self.assertEqual(response.status, 403)
                    response.read()
            finally:
                release.set()
                if worker.ident is not None:
                    worker.join(5)
            self.assertFalse(worker.is_alive())
            self.assertEqual(final, [{"runID": fixture.run_id, "messagePostAttempts": 1}])

    def test_partial_request_line_prevents_final_count(self):
        fixture = DockQuitFixture()
        with DockQuitServer(fixture) as server:
            self.assertTrue(server.request_drain())
            with socket.create_connection(server.server_address, timeout=1) as app:
                app.sendall(b"POST /api/v4/po")
                app.shutdown(socket.SHUT_WR)
                with self.assertRaisesRegex(OSError, "did not observe every request"):
                    server.drain()

    def test_control_drain_publishes_zero_only_after_authenticated_request(self):
        # Exercise the CLI entry function, using the fixture's own ready and final files.
        ready = threading.Event()
        original_serve = DockQuitServer.serve_forever

        def serve_until_drained(server):
            ready.set()
            original_serve(server)

        with tempfile.TemporaryDirectory() as scratch:
            directory = Path(scratch) / "fixture"
            errors = []

            def serve():
                try:
                    dock.serve(directory)
                except Exception as error:
                    errors.append(error)

            with patch.object(DockQuitServer, "serve_forever", serve_until_drained):
                worker = threading.Thread(target=serve, daemon=True)
                worker.start()
                self.assertTrue(ready.wait(5))
                metadata = json.loads((directory / "ready.json").read_text())
                token = (directory / "control-token").read_text()
                connection = http.client.HTTPConnection("127.0.0.1", metadata["port"], timeout=5)
                try:
                    connection.request("POST", dock.DRAIN, b"")
                    response = connection.getresponse()
                    self.assertEqual(response.status, 403)
                    response.read()
                    self.assertFalse((directory / "final.json").exists())
                    connection.request("POST", dock.DRAIN, b"", {"Authorization": f"Bearer {token}"})
                    response = connection.getresponse()
                    self.assertEqual(response.status, 202)
                    response.read()
                finally:
                    connection.close()
                worker.join(5)
                self.assertFalse(worker.is_alive())
                self.assertEqual(errors, [])
                self.assertEqual(
                    json.loads((directory / "final.json").read_text()),
                    {"runID": metadata["runID"], "messagePostAttempts": 0},
                )
