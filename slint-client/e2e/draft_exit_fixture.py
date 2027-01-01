"""Loopback HTTP fixture for macos.swift's four draft-exit modes. No stock server.

Serve each run in a fresh directory:
    python3 draft_exit_fixture.py serve /path/to/new-run-dir

Use the reported upstream port with loopback_gate.py from 17e2d5a and
--count-post-attempts. Export driver-env.sh, set MM_TEST_URL to the relay URL,
and set MM_TEST_DRAFT_EXIT, MM_TEST_DRAFT_EXIT_UID and MM_TEST_DRAFT_EXIT_HOME
for the approved disposable console user. Pass scenario.json to the driver.
After the driver succeeds, verify the upstream directly:
    python3 draft_exit_fixture.py check /path/to/run-dir
Restart both fixture and relay for each mode.
"""

import argparse
import json
import secrets
import shlex
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.error import URLError
from urllib.parse import parse_qs, urlsplit
from urllib.request import ProxyHandler, build_opener


UPSTREAM_STATS = "/__postroom_fixture/upstream-posts"
CONTROL_MESSAGE = "Synthetic draft-exit readback control"


def fixture_id():
    return secrets.token_hex(13)


class Fixture:
    def __init__(self):
        now = int(time.time() * 1000)
        self.run_id = fixture_id()
        self.team = {"id": fixture_id(), "name": "draft-exit", "display_name": "Draft Exit"}
        self.author = {"id": fixture_id(), "username": "fixture-author", "roles": "system_user"}
        self.peer = {"id": fixture_id(), "username": "fixture-peer", "roles": "system_user"}
        self.password = secrets.token_hex(16)
        self.token_a, self.token_b = secrets.token_hex(16), secrets.token_hex(16)
        self.channels = {
            channel_id: {
                "id": channel_id, "team_id": self.team["id"], "name": slug,
                "display_name": title, "type": "O", "delete_at": 0, "last_post_at": now,
            }
            for channel_id, slug, title in (
                (fixture_id(), "quit-draft", "Quit Draft"),
                (fixture_id(), "alternate", "Alternate"),
                (fixture_id(), "readback-control", "Readback Control"),
            )
        }
        self.channel, self.alternate, self.control = self.channels
        self.catalogs = {user["id"]: self.catalog(user["id"]) for user in (self.author, self.peer)}
        self.root, self.reply = sorted((fixture_id(), fixture_id()))
        self.posts = {
            self.root: self.post(self.root, self.channel, "Seeded root", now - 2, reply_count=1),
            self.reply: self.post(self.reply, self.channel, "Seeded reply", now - 1, root_id=self.root),
        }
        self.lock = threading.Lock()
        self.attempts = self.anonymous = self.controls = self.unexpected = 0

    def post(self, post_id, channel, message, timestamp, root_id="", reply_count=0):
        return {
            "id": post_id, "channel_id": channel, "message": message,
            "user_id": self.peer["id"], "create_at": timestamp, "update_at": timestamp,
            "root_id": root_id, "reply_count": reply_count, "type": "", "delete_at": 0,
        }

    def catalog(self, actor):
        categories = [
            {
                "id": fixture_id(), "type": kind, "display_name": title,
                "user_id": actor, "team_id": self.team["id"], "sorting": "manual",
                "collapsed": False, "muted": False, "channel_ids": channels,
            }
            for kind, title, channels in (
                ("favorites", "Favorites", []),
                ("channels", "Channels", list(self.channels)),
                ("direct_messages", "Direct Messages", []),
            )
        ]
        return {"order": [row["id"] for row in categories], "categories": categories}

    def find_post(self, post_id):
        with self.lock:
            return self.posts.get(post_id)

    def scenario(self):
        return {
            "serverVersion": "postroom-synthetic-http",
            "channel": self.channels[self.channel]["display_name"],
            "channelID": self.channel, "search": "Quit Draft",
            "alternate": self.channels[self.alternate]["display_name"],
            "alternateID": self.alternate, "sent": "Seeded root",
            "reply": "Seeded reply", "draft": "Synthetic draft exit",
        }

    def stats(self):
        with self.lock:
            return {
                "runID": self.run_id, "attempts": self.attempts, "anonymous": self.anonymous,
                "controls": self.controls, "unexpected": self.unexpected, "posts": len(self.posts),
            }

    def create_post(self, auth, body, *, empty=False):
        with self.lock:
            self.attempts += 1
            if self.attempts == 1 and not auth and empty:
                self.anonymous += 1
                return 401, {}
            if (auth == f"Bearer {self.token_b}" and not self.controls
                and self.anonymous == 1
                and body == {"channel_id": self.control, "message": CONTROL_MESSAGE}):
                self.controls += 1
                post_id = fixture_id()
                post = self.post(post_id, self.control, CONTROL_MESSAGE, int(time.time() * 1000))
                self.posts[post_id] = post
                return 201, post
            self.unexpected += 1
            return 403, {}

    def page(self, channel=None, *, thread=False, roots_only=False):
        with self.lock:
            posts = {
                post_id: post for post_id, post in self.posts.items()
                if (thread and post_id in (self.root, self.reply))
                or (post["channel_id"] == channel and (not roots_only or not post["root_id"]))
            }
        return {"order": list(reversed(posts)), "posts": posts}


class Server(ThreadingHTTPServer):
    def __init__(self, fixture):
        self.fixture = fixture
        super().__init__(("127.0.0.1", 0), Handler)


class Handler(BaseHTTPRequestHandler):
    # The relay classifies one request per connection. Never reuse connections.
    protocol_version = "HTTP/1.0"

    def setup(self):
        self.request.settimeout(5)
        super().setup()

    def log_message(self, _format, *_args):
        pass

    def reply(self, status, data, token=None):
        if status >= 400:
            data = {"status_code": status, "message": "Synthetic fixture response"}
        encoded = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.send_header("Connection", "close")
        if token:
            self.send_header("Token", token)
        self.end_headers()
        self.wfile.write(encoded)

    def json_body(self):
        size = int(self.headers.get("Content-Length", "0"))
        if not 0 <= size <= 65536 or self.headers.get("Transfer-Encoding"):
            raise ValueError("Invalid fixture request body")
        return json.loads(self.rfile.read(size)) if size else None

    def do_POST(self):
        fixture = self.server.fixture
        path = urlsplit(self.path).path
        auth = self.headers.get("Authorization")
        try:
            body = self.json_body()
        except (ValueError, TimeoutError):
            if path == "/api/v4/posts":
                self.reply(*fixture.create_post(auth, None))
            else:
                self.reply(400, {})
            return
        if path == "/api/v4/posts":
            empty = int(self.headers.get("Content-Length", "0")) == 0
            self.reply(*fixture.create_post(auth, body, empty=empty))
        elif path == "/api/v4/users/login":
            if body == {"login_id": fixture.author["username"], "password": fixture.password}:
                self.reply(200, fixture.author, fixture.token_a)
            else:
                self.reply(401, {})
        elif auth != f"Bearer {fixture.token_a}":
            self.reply(401, {})
        elif path == "/api/v4/users/ids" and isinstance(body, list):
            self.reply(200, [user for user in (fixture.author, fixture.peer) if user["id"] in body])
        elif path == "/api/v4/roles/names" and isinstance(body, list):
            self.reply(200, [
                {"name": name, "permissions": ["create_post"], "delete_at": 0} for name in body
            ])
        elif path in ("/api/v4/channels/members/me/view", "/api/v4/users/logout"):
            self.reply(200, {"status": "OK"})
        else:
            self.reply(404, {})

    def do_GET(self):
        fixture = self.server.fixture
        target = urlsplit(self.path)
        path = target.path
        if path == UPSTREAM_STATS:
            self.reply(200, fixture.stats())
            return
        auth = self.headers.get("Authorization")
        user = {f"Bearer {fixture.token_a}": fixture.author,
                f"Bearer {fixture.token_b}": fixture.peer}.get(auth)
        if user is None:
            self.reply(401, {})
            return
        actor, team = user["id"], fixture.team["id"]
        members = [
            {"channel_id": channel, "user_id": actor, "roles": "channel_user"}
            for channel in fixture.channels
        ]
        routes = {
            "/api/v4/users/me": user,
            "/api/v4/users/me/teams": [fixture.team],
            "/api/v4/users/me/channels": list(fixture.channels.values()),
            "/api/v4/users/me/preferences": [],
            f"/api/v4/users/me/teams/{team}/channels/members": members,
            f"/api/v4/teams/{team}/members/{actor}": {
                "team_id": team, "user_id": actor, "roles": "team_user", "delete_at": 0,
            },
        }
        for member in members:
            channel = member["channel_id"]
            routes[f"/api/v4/channels/{channel}"] = fixture.channels[channel]
            routes[f"/api/v4/channels/{channel}/members/{actor}"] = member
            if path == f"/api/v4/channels/{channel}/posts":
                roots_only = parse_qs(target.query).get("collapsedThreads") == ["true"]
                self.reply(200, fixture.page(channel=channel, roots_only=roots_only))
                return
        if path == f"/api/v4/posts/{fixture.root}/thread":
            self.reply(200, fixture.page(thread=True))
        elif (post_id := path.removeprefix("/api/v4/posts/")) != path:
            post = fixture.find_post(post_id)
            if post is None:
                self.reply(404, {})
            else:
                self.reply(200, post)
        elif path == f"/api/v4/users/{actor}/teams/{team}/channels/categories":
            self.reply(200, fixture.catalogs[actor])
        elif path == "/api/v4/websocket":
            self.reply(503, {})
        elif path in routes:
            self.reply(200, routes[path])
        else:
            self.reply(404, {})


class HeaderReader:
    def __init__(self, stream):
        self.stream = stream
        self.terminated = False

    def readline(self, limit):
        line = self.stream.readline(limit)
        self.terminated = line in (b"\r\n", b"\n")
        return line


class CompleteRequestHandler(Handler):
    def parse_request(self):
        if not self.raw_requestline.endswith(b"\n"):
            self.server.observe_connection("partialRequestLines")
            self.close_connection = True
            return False
        stream = self.rfile
        headers = HeaderReader(stream)
        # http.client.parse_headers also stops at EOF, which is not a blank line.
        self.rfile = headers
        try:
            parsed = super().parse_request()
        finally:
            self.rfile = stream
        if parsed and not headers.terminated:
            self.server.observe_connection("incompleteRequestHeaders")
            self.close_connection = True
            return False
        return parsed


def serve(directory):
    directory.mkdir(mode=0o700)
    fixture = Fixture()
    with Server(fixture) as server:
        port = server.server_port
        (directory / "scenario.json").write_text(json.dumps(fixture.scenario()), encoding="utf-8")
        env = {
            "MM_TEST_PEER_URL": f"http://127.0.0.1:{port}",
            "MM_TEST_USER_A": fixture.author["username"],
            "MM_TEST_PASSWORD_A": fixture.password,
            "MM_TEST_TOKEN_A": fixture.token_a,
            "MM_TEST_TOKEN_B": fixture.token_b,
            "MM_TEST_CHANNEL": fixture.control,
        }
        (directory / "driver-env.sh").write_text(
            "".join(f"export {name}={shlex.quote(value)}\n" for name, value in env.items()),
            encoding="utf-8",
        )
        with (directory / "ready.tmp").open("x", encoding="utf-8") as ready:
            json.dump({"port": port, "runID": fixture.run_id}, ready)
        (directory / "ready.tmp").rename(directory / "ready.json")
        print(f"Synthetic HTTP upstream port {port}", flush=True)
        server.serve_forever()


def check(directory):
    ready = json.loads((directory / "ready.json").read_text(encoding="utf-8"))
    port = ready["port"]
    if type(port) is not int or not 1024 <= port <= 65535:
        raise ValueError("Invalid loopback fixture port")
    opener = build_opener(ProxyHandler({}))
    with opener.open(f"http://127.0.0.1:{port}{UPSTREAM_STATS}", timeout=5) as response:
        observed = json.load(response)
    expected = {
        "runID": ready["runID"], "attempts": 2, "anonymous": 1,
        "controls": 1, "unexpected": 0, "posts": 3,
    }
    if observed != expected:
        raise ValueError(f"Unexpected upstream counters: {observed}")
    print("Upstream observed one anonymous canary, one peer control, and zero client message POSTs.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("serve", "check"))
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    try:
        (serve if args.command == "serve" else check)(args.directory)
    except KeyboardInterrupt:
        if args.command != "serve":
            raise
    except (OSError, ValueError, URLError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
