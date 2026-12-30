import http.client
import json
import tempfile
import threading
import unittest
from pathlib import Path

from draft_exit_fixture import CONTROL_MESSAGE, UPSTREAM_STATS, Fixture, Server, check


class DraftExitFixtureTest(unittest.TestCase):
    def setUp(self):
        self.fixture = Fixture()
        self.server = Server(self.fixture)
        thread = threading.Thread(target=self.server.serve_forever)
        thread.start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(self.server.shutdown)

    def request(self, method, path, *, token=None, body=None, port=None):
        headers = {}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        if body is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(body)
        with self.subTest(method=method, path=path):
            connection = http.client.HTTPConnection("127.0.0.1", port or self.server.server_port, timeout=5)
            try:
                connection.request(method, path, body=body, headers=headers)
                with connection.getresponse() as response:
                    self.assertEqual(response.getheader("Connection"), "close")
                    return response.status, json.load(response), response.getheader("Token")
            finally:
                connection.close()

    def test_driver_login_history_and_independent_post_witness(self):
        fixture = self.fixture
        status, user, token = self.request("POST", "/api/v4/users/login", body={
            "login_id": fixture.author["username"], "password": fixture.password,
        })
        self.assertEqual((status, user, token), (200, fixture.author, fixture.token_a))
        status, channels, _ = self.request("GET", "/api/v4/users/me/channels", token=token)
        self.assertEqual(status, 200)
        self.assertEqual({row["id"] for row in channels},
                         {fixture.channel, fixture.alternate, fixture.control})
        channel_path = f"/api/v4/channels/{fixture.channel}/posts"
        controls_path = f"/api/v4/channels/{fixture.control}/posts"
        _, before, _ = self.request("GET", channel_path, token=fixture.token_b)
        _, collapsed, _ = self.request("GET", channel_path + "?collapsedThreads=true", token=token)
        _, thread, _ = self.request("GET", f"/api/v4/posts/{fixture.root}/thread", token=token)
        self.assertEqual(list(collapsed["posts"]), [fixture.root])
        self.assertEqual(set(thread["posts"]), {fixture.root, fixture.reply})
        self.assertEqual(thread["posts"][fixture.reply]["root_id"], fixture.root)
        self.assertEqual(min(before["posts"]), fixture.root)
        self.assertEqual(self.request("GET", UPSTREAM_STATS)[1]["attempts"], 0)

        self.assertEqual(self.request("POST", "/api/v4/posts")[0], 401)
        body = {"channel_id": fixture.control, "message": CONTROL_MESSAGE}
        status, control, _ = self.request("POST", "/api/v4/posts", token=fixture.token_b, body=body)
        self.assertEqual(status, 201)
        self.assertEqual(set(self.request("GET", controls_path, token=fixture.token_b)[1]["posts"]),
                         {control["id"]})
        self.assertEqual(self.request("GET", channel_path, token=fixture.token_b)[1], before)

        with tempfile.TemporaryDirectory() as scratch:
            directory = Path(scratch)
            ready = {"port": self.server.server_port, "runID": fixture.run_id}
            (directory / "ready.json").write_text(json.dumps(ready))
            check(directory)
            # Even a POST rejected before creation must invalidate the result.
            self.assertEqual(self.request("POST", "/api/v4/posts", token=token, body=body)[0], 403)
            with self.assertRaisesRegex(ValueError, "Unexpected upstream counters"):
                check(directory)
            self.assertEqual(self.request("GET", UPSTREAM_STATS)[1]["posts"], 3)

    def test_remembered_session_reads_directory_and_managed_thread(self):
        fixture = self.fixture
        status, user, token = self.request("POST", "/api/v4/users/login", body={
            "login_id": fixture.author["username"], "password": fixture.password,
        })
        self.assertEqual(status, 200)
        actor, team = user["id"], fixture.team["id"]

        # Every request makes a separate connection. Resume uses the same
        # token and user, with no second password login.
        status, resumed, _ = self.request("GET", "/api/v4/users/me", token=token)
        self.assertEqual((status, resumed), (200, user))
        self.assertEqual(self.request("GET", "/api/v4/users/me")[0], 401)
        self.assertEqual(
            self.request("GET", "/api/v4/users/me/teams", token=token)[:2],
            (200, [fixture.team]),
        )
        status, memberships, _ = self.request(
            "GET", f"/api/v4/users/me/teams/{team}/channels/members", token=token,
        )
        self.assertEqual(status, 200)
        self.assertEqual({(row["channel_id"], row["user_id"]) for row in memberships},
                         {(channel, actor) for channel in fixture.channels})

        # A visible thread loads its channel timeline, thread page and exact
        # self-membership before the managed view can become ready.
        channel_path = f"/api/v4/channels/{fixture.channel}"
        status, timeline, _ = self.request(
            "GET", channel_path + "/posts?per_page=60&collapsedThreads=true", token=token,
        )
        self.assertEqual((status, timeline["order"]), (200, [fixture.root]))
        status, thread, _ = self.request("GET", f"/api/v4/posts/{fixture.root}/thread", token=token)
        self.assertEqual(status, 200)
        self.assertEqual(set(thread["posts"]), {fixture.root, fixture.reply})
        status, membership, _ = self.request("GET", f"{channel_path}/members/{actor}", token=token)
        self.assertEqual((status, membership["channel_id"], membership["user_id"]),
                         (200, fixture.channel, actor))
        self.assertEqual(self.request("GET", f"{channel_path}/members/{fixture.peer['id']}", token=token)[0], 404)

        # The posting check after the visible editor settles includes a
        # separate bare GET for the reply root and requires explicit delete_at.
        with self.subTest("posting access"):
            team_member = self.request("GET", f"/api/v4/teams/{team}/members/{actor}", token=token)[1]
            roles = sorted({user["roles"], membership["roles"], team_member["roles"]})
            status, definitions, _ = self.request("POST", "/api/v4/roles/names", token=token, body=roles)
            self.assertEqual((status, [row["name"] for row in definitions]), (200, roles))
            status, root, _ = self.request("GET", f"/api/v4/posts/{fixture.root}", token=token)
            self.assertEqual(status, 200)
            self.assertEqual((root["id"], root["channel_id"], root["root_id"], root["delete_at"]),
                             (fixture.root, fixture.channel, "", 0))

        with self.subTest("sidebar inventory"):
            route = f"/api/v4/users/{actor}/teams/{team}/channels/categories"
            status, catalog, _ = self.request("GET", route, token=token)
            self.assertEqual(status, 200)
            self.assertEqual(catalog["order"], [row["id"] for row in catalog["categories"]])
            self.assertEqual([row["type"] for row in catalog["categories"]],
                             ["favorites", "channels", "direct_messages"])
            self.assertEqual(set(catalog["categories"][1]["channel_ids"]), set(fixture.channels))
            for row in catalog["categories"]:
                self.assertEqual((row["user_id"], row["team_id"]), (actor, team))
                self.assertEqual((row["sorting"], row["muted"], row["collapsed"]),
                                 ("manual", False, False))
            self.assertEqual(self.request("GET", route, token=fixture.token_b)[0], 404)

        self.assertEqual(self.request("GET", UPSTREAM_STATS)[1]["attempts"], 0)
