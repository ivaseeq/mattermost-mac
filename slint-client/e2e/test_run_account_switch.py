import socket
import unittest
from http.client import HTTPConnection
from pathlib import Path
from tempfile import TemporaryDirectory

from run_account_switch import (
    BRANCH, HERE, HOOK, RunFailed, SwitchServer, installation, post_control, prepare, snapshot,
    twin_installations, zero_posts,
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


if __name__ == "__main__":
    unittest.main()
