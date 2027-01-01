"""One loopback-only file upload and one reply to a preseeded root."""

from collections import Counter
import http.client
from http.server import ThreadingHTTPServer
import json
from threading import Event
import time
from urllib.parse import parse_qs, urlsplit

from daily_ax_fixture import DailyFixture, DailyHandler, DailyServer
from draft_exit_fixture import fixture_id


def attachment_clock_ns():
    return time.clock_gettime_ns(time.CLOCK_MONOTONIC)


class AttachmentFixture(DailyFixture):
    def __init__(self):
        super().__init__()
        self.filename = f"reply-{fixture_id()}.txt"
        self.payload = f"Synthetic attachment {fixture_id()}\n".encode()
        self.file_id = fixture_id()
        self.reply_text = f"Synthetic attachment reply {fixture_id()}"
        self.root_text = self.posts[self.root]["message"]
        self.uploads = 0
        self.upload: bytes | None = None
        self.first_reply_post_ns = None
        self.history_get_a = False
        self.history_write_a = False

    def info(self):
        return {"id": self.file_id, "name": self.filename, "size": len(self.payload),
                "mime_type": "text/plain", "channel_id": self.channel,
                "user_id": self.author["id"], "post_id": self.answer["id"] if self.answer else ""}

    def observe_reply_post(self, actor, received_ns):
        with self.lock:
            if self.first_reply_post_ns is None or received_ns < self.first_reply_post_ns:
                self.first_reply_post_ns = received_ns
            self.counts[actor or "unknown"] += 1
            if not self.armed:
                self.early_posts += 1
            return self.armed and self.counts == {"a": 1} and actor == "a"

    def arm(self, valid_request):
        with self.lock:
            self.arm_attempts += 1
            if (not valid_request or self.arm_attempts != 1 or self.counts
                    or self.uploads != 1 or self.upload is None):
                return False
            self.armed = True
            return True

    def submit(self, actor, body, allowed_phase):
        with self.lock:
            if (not allowed_phase or actor != "a" or self.answer or not isinstance(body, dict)
                    or body.get("channel_id") != self.channel or body.get("root_id") != self.root
                    or body.get("message") != self.reply_text or body.get("file_ids") != [self.file_id]
                    or not isinstance(body.get("pending_post_id"), str) or not body["pending_post_id"]):
                return 403, {}
            self.answer = self.post(fixture_id(), self.channel, self.reply_text,
                                    int(time.time() * 1000), root_id=self.root)
            self.answer.update(user_id=self.author["id"], file_ids=[self.file_id],
                               pending_post_id=body["pending_post_id"])
            self.answer["metadata"] = {"files": [self.info()]}
            self.posts[self.root]["reply_count"] += 1
            self.posts[self.answer["id"]] = self.answer
            return 201, self.answer


class AttachmentHandler(DailyHandler):
    def is_author_history(self):
        fixture = self.server.fixture
        return (urlsplit(self.path).path == f"/api/v4/channels/{fixture.channel}/posts"
                and fixture.actor(self.headers.get_all("Authorization", [])) == "a")

    def reply(self, status, data, token=None):
        sent = super().reply(status, data, token)
        if sent and self.command == "GET" and status == 200 and self.is_author_history():
            fixture = self.server.fixture
            with fixture.lock:
                post = data["posts"].get(fixture.root)
                if (fixture.root in data["order"] and post
                        and post["channel_id"] == fixture.channel and post["message"] == fixture.root_text):
                    fixture.history_write_a = True
        return sent

    def do_POST(self):
        received_ns = attachment_clock_ns()
        target = urlsplit(self.path)
        if target.path == "/api/v4/posts":
            fixture = self.server.fixture
            actor = fixture.actor(self.headers.get_all("Authorization", []))
            allowed = fixture.observe_reply_post(actor, received_ns)
            try:
                body = self.json_body()
            except (ValueError, OSError):
                body = None
            return self.reply(*fixture.submit(actor, body, allowed))
        if target.path != "/api/v4/files":
            return super().do_POST()
        fixture = self.server.fixture
        with fixture.lock:
            fixture.uploads += 1
            allowed = (fixture.uploads == 1 and not fixture.counts
                       and fixture.actor(self.headers.get_all("Authorization", [])) == "a"
                       and parse_qs(target.query, keep_blank_values=True) ==
                       {"channel_id": [fixture.channel], "filename": [fixture.filename]}
                       and self.headers.get_all("Content-Type") == ["application/octet-stream"]
                       and self.headers.get_all("Content-Length") == [str(len(fixture.payload))]
                       and not self.headers.get_all("Transfer-Encoding"))
        if not allowed or (payload := self.rfile.read(len(fixture.payload))) != fixture.payload:
            return self.reply(403, {})
        with fixture.lock:
            fixture.upload = payload
        self.reply(201, {"file_infos": [fixture.info()]})

    def do_GET(self):
        target = urlsplit(self.path)
        fixture = self.server.fixture
        file_path = f"/api/v4/files/{fixture.file_id}"
        actor = fixture.actor(self.headers.get_all("Authorization", []))
        if self.is_author_history():
            with fixture.lock:
                fixture.history_get_a = True
        if target.path == "/api/v4/websocket":
            return self.reply(503, {})
        if target.path == file_path + "/info" and actor and fixture.upload is not None:
            return self.reply(200, fixture.info())
        if target.path == file_path and actor == "b" and fixture.answer:
            self.send_response(200)
            self.send_header("Content-Length", str(len(fixture.upload)))
            self.send_header("Content-Type", "application/octet-stream")
            self.end_headers()
            self.wfile.write(fixture.upload)
            return
        return super().do_GET()


class AttachmentServer(DailyServer):
    def __init__(self):
        self.fixture = AttachmentFixture()
        self.stopping = Event()
        self.drained = False
        self.connections = Counter()
        ThreadingHTTPServer.__init__(self, ("127.0.0.1", 0), AttachmentHandler)

    def history_checks(self):
        with self.fixture.lock:
            return {"authorChannelHistoryGET": self.fixture.history_get_a,
                    "authorChannelHistory200WrittenWithSeed": self.fixture.history_write_a,
                    "listenerDrained": self.drained}

    def verify_peer_read(self):
        fixture = self.fixture
        connection = http.client.HTTPConnection("127.0.0.1", self.server_port, timeout=5)

        def get(path):
            connection.request("GET", "/api/v4/" + path,
                               headers={"Authorization": f"Bearer {fixture.token_b}"})
            response = connection.getresponse()
            if response.status != 200:
                raise ValueError("Independent peer read failed.")
            return response.read()

        try:
            if json.loads(get("users/me"))["id"] != fixture.peer["id"]:
                raise ValueError("Unexpected peer identity.")
            posts = json.loads(get(f"posts/{fixture.root}/thread"))["posts"]
            replies = [post for post in posts.values() if post["root_id"] == fixture.root]
            if (len(replies) != 1 or replies[0] != fixture.answer
                    or replies[0]["user_id"] != fixture.author["id"]
                    or replies[0]["file_ids"] != [fixture.file_id]
                    or get(f"files/{fixture.file_id}") != fixture.payload):
                raise ValueError("Independent peer read did not match the exact reply and bytes.")
        finally:
            connection.close()

    def verify_attempts(self):
        fixture = self.fixture
        if (not self.drained or any(self.connections[name] for name in self.observation_errors)
                or fixture.uploads != 1 or fixture.counts != {"a": 1}
                or fixture.arm_attempts != 1 or not fixture.armed
                or fixture.early_posts or not fixture.answer):
            raise ValueError("Expected exactly one accepted file upload and one reply attempt.")

    def verify_press_order(self, press_started_ns):
        received_ns = self.fixture.first_reply_post_ns
        if (not self.drained or type(press_started_ns) is not int or press_started_ns <= 0
                or received_ns is None or received_ns <= press_started_ns):
            raise ValueError("The first reply POST was not observed strictly after AXPress began.")
