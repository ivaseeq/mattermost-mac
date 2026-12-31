import http.client
import json
from pathlib import Path
import socket
import tempfile
import threading
import unittest
from unittest.mock import patch

from dock_quit_401_fixture import DockQuitFixture, DockQuitServer, POSTS
import dock_quit_401_fixture as dock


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
