"""Loopback server and response-dropping relay for one synthetic thread reply."""

from collections import Counter
from http.client import HTTPConnection
from http.server import ThreadingHTTPServer
import json
import socket
from threading import Event
from urllib.parse import parse_qs, urlsplit

from daily_ax_fixture import DailyFixture, DailyHandler, DailyServer
from draft_exit_fixture import CompleteRequestHandler, fixture_id

POSTS = "/api/v4/posts"


class OutboxFixture(DailyFixture):
    def __init__(self, directory):
        super().__init__()
        self.ack = directory / "dropped-ack.json"
        self.dropped = Event()
        self.reopened = directory / "reopened"

    def submit(self, actor, body, allowed_phase):
        with self.lock:
            if (not allowed_phase or actor != "a" or self.answer or not isinstance(body, dict)
                    or body.get("channel_id") != self.channel or body.get("root_id") != self.root
                    or body.get("message") != self.reply_text or body.get("file_ids", [])
                    or not isinstance(marker := body.get("pending_post_id"), str) or not marker
                    or body.get("props", {}).get("postroom_pending_id") != marker):
                return 403, {}
            self.answer = self.post(fixture_id(), self.channel, self.reply_text,
                                    self.posts[self.root]["create_at"] + 1, root_id=self.root)
            self.answer.update(user_id=self.author["id"], pending_post_id=marker,
                               props={"postroom_pending_id": marker})
            self.posts[self.answer["id"]] = self.answer
            return 201, self.answer


class UpstreamHandler(DailyHandler):
    def reply(self, status, data, token=None):
        fixture = self.server.fixture
        if (self.command == "GET" and status == 200 and not fixture.reopened.exists()
                and fixture.actor(self.headers.get_all("Authorization", [])) == "a"):
            with fixture.lock:
                hidden = fixture.answer["id"] if fixture.answer else None
            if hidden is not None:
                if isinstance(data, dict) and data.get("id") == hidden:
                    return super().reply(404, {})
                if isinstance(data, dict) and hidden in data.get("posts", {}):
                    data = {**data, "posts": {key: post for key, post in data["posts"].items() if key != hidden},
                            "order": [key for key in data["order"] if key != hidden]}
        return super().reply(status, data, token)

    def do_GET(self):
        if urlsplit(self.path).path == "/api/v4/websocket":
            return self.reply(503, {})
        return super().do_GET()


class RelayHandler(CompleteRequestHandler):
    rbufsize = 0

    def log_error(self, *_):
        self.server.observe_connection("httpParseOrTimeouts")

    def forward(self):
        relay = self.server
        fixture = relay.fixture
        path = urlsplit(self.path)
        if not path.path.startswith("/api/v4/") or path.scheme or path.netloc or path.fragment:
            raise ValueError("Unexpected relay route.")
        is_post = self.command == "POST" and path.path == POSTS
        if is_post:
            with fixture.lock:
                relay.post_attempts += 1
                first = relay.post_attempts == 1
        lengths = self.headers.get_all("Content-Length", [])
        if len(lengths) > 1 or self.headers.get_all("Transfer-Encoding"):
            raise ValueError("Invalid relay framing.")
        length = int(lengths[0]) if lengths else 0
        if not 0 <= length <= 65536:
            raise ValueError("Invalid relay body size.")
        body = self.rfile.read(length)
        if len(body) != length:
            raise ValueError("Incomplete relay request.")
        headers = {}
        for key in ("Authorization", "Content-Type"):
            values = self.headers.get_all(key, [])
            if len(values) > 1:
                raise ValueError("Ambiguous relay headers.")
            if values:
                headers[key] = values[0]
        connection = HTTPConnection("127.0.0.1", relay.upstream, timeout=5)
        try:
            connection.request(self.command, self.path, body, headers)
            response = connection.getresponse()
            payload = response.read()
            if is_post and first and response.status == 201:
                reply = json.loads(payload)
                with fixture.lock:
                    if reply != fixture.answer:
                        raise ValueError("The suppressed response did not match the committed reply.")
                # The downstream socket receives no response bytes for this POST.
                self.connection.shutdown(socket.SHUT_WR)
                temporary_ack = fixture.ack.with_suffix(".tmp")
                with temporary_ack.open("x", encoding="utf-8") as file:
                    json.dump({key: reply[key] for key in ("id", "pending_post_id")}, file)
                temporary_ack.rename(fixture.ack)
                fixture.dropped.set()
                return
            self.send_response(response.status)
            for key in ("Content-Type", "Token"):
                if (value := response.getheader(key)) is not None:
                    self.send_header(key, value)
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            try:
                self.end_headers()
                self.wfile.write(payload)
            except (BrokenPipeError, ConnectionResetError):
                if self.command != "GET" or length:
                    raise
            else:
                # The product uses this exact read to reconcile the persisted attempt.
                if (self.command == "GET" and response.status == 200 and fixture.reopened.is_file()
                        and path.path == f"/api/v4/channels/{fixture.channel}/posts"
                        and parse_qs(path.query).get("per_page") == ["60"]
                        and fixture.actor(self.headers.get_all("Authorization", [])) == "a"):
                    posts = json.loads(payload)["posts"]
                    with fixture.lock:
                        if fixture.answer and posts.get(fixture.answer["id"]) == fixture.answer:
                            relay.connections["recoveryHistoryResponses"] += 1
        finally:
            connection.close()

    do_GET = do_POST = do_PUT = forward


class OutboxServer(DailyServer):
    def __init__(self, fixture, handler, upstream=None):
        self.fixture = fixture
        self.stopping = Event()
        self.drained = False
        self.connections = Counter()
        self.post_attempts = 0
        self.upstream = upstream
        ThreadingHTTPServer.__init__(self, ("127.0.0.1", 0), handler)


def verify(upstream, relay):
    fixture = upstream.fixture
    if (not upstream.drained or not relay.drained
            or any(server.connections[key] for server in (upstream, relay) for key in server.observation_errors)
            or relay.post_attempts != 1 or fixture.counts != {"a": 1} or fixture.early_posts
            or fixture.arm_attempts != 1 or not fixture.answer or not fixture.dropped.is_set()
            or not fixture.reopened.is_file() or not relay.connections["recoveryHistoryResponses"]):
        raise ValueError("Incomplete outbox evidence.")
    observed = json.loads(fixture.ack.read_bytes())
    if observed != {key: fixture.answer[key] for key in ("id", "pending_post_id")}:
        raise ValueError("The lost response did not identify the committed reply.")
