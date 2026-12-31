"""Loopback-only server for the daily AX send/reply smoke."""

import base64
from collections import Counter
import hashlib
from http.server import ThreadingHTTPServer
import json
from select import select
from struct import pack, unpack
from threading import Event
import time
from urllib.parse import urlsplit

from draft_exit_fixture import Fixture, Handler, fixture_id
from seed import CHANNEL_AUTHOR_POST, CHANNEL_PEER_POST


class DailyEvidenceError(ValueError):
    def __init__(self, checks):
        super().__init__("The completed fixture did not confirm the daily AX evidence.")
        self.checks = checks


class DailyFixture(Fixture):
    def __init__(self):
        super().__init__()
        self.channels[self.channel]["display_name"] = "Coastal Launch"
        self.channels[self.alternate]["display_name"] = "Design Notes"
        self.posts[self.root].update(message=CHANNEL_AUTHOR_POST, user_id=self.author["id"], reply_count=0)
        self.posts[self.reply].update(message=CHANNEL_PEER_POST, root_id="")
        marker = fixture_id()
        self.return_probe = "Synthetic Return probe"
        self.sent_text = self.return_probe + " | Send " + marker
        self.reply_text = "Synthetic peer reply " + marker
        self.arm_token = fixture_id()
        self.arm_attempts = 0
        self.armed = False
        self.counts = Counter()
        self.early_posts = 0
        self.sent = self.answer = None
        self.answer_notified = self.answer_read_by_a = False
        self.websocket_upgraded = self.websocket_authenticated = False

    def scenario(self):
        return dict(super().scenario(), serverVersion="postroom-synthetic-daily-ax",
                    search="Coastal Launch", returnProbe=self.return_probe, sent=self.sent_text, reply=self.reply_text)

    def actor(self, values):
        if values == [f"Bearer {self.token_a}"]:
            return "a"
        if values == [f"Bearer {self.token_b}"]:
            return "b"
        return None

    def arm(self, valid_request):
        with self.lock:
            self.arm_attempts += 1
            if not valid_request or self.arm_attempts != 1 or self.counts:
                return False
            self.armed = True
            return True

    def observe_post(self, actor):
        with self.lock:
            self.counts[actor or "unknown"] += 1
            if not self.armed:
                self.early_posts += 1
            return self.armed and (
                (actor == "a" and self.sent is None) or
                (actor == "b" and self.sent is not None and self.answer is None)
            )

    def submit(self, actor, body, allowed_phase):
        with self.lock:
            if (not allowed_phase or not isinstance(body, dict)
                    or body.get("channel_id") != self.channel or body.get("file_ids")):
                return 403, {}
            root = body.get("root_id", "")
            message = body.get("message")
            pending = body.get("pending_post_id")
            if (actor == "a" and self.sent is None and root == "" and message == self.sent_text
                    and isinstance(pending, str) and pending):
                row = self.post(fixture_id(), self.channel, message, int(time.time() * 1000))
                row.update(user_id=self.author["id"], pending_post_id=pending,
                           props={"postroom_pending_id": pending})
                self.sent = row
            elif (actor == "b" and self.sent and self.answer is None
                  and root == self.sent["id"] and message == self.reply_text):
                row = self.post(fixture_id(), self.channel, message, int(time.time() * 1000), root_id=root)
                self.answer = row
                self.posts[root] = dict(self.sent, reply_count=1)
            else:
                return 403, {}
            self.posts[row["id"]] = row
            return 201, row

    def thread_page(self, root):
        with self.lock:
            target = self.posts.get(root)
            if not target or target["root_id"]:
                return None
            posts = {key: post for key, post in self.posts.items() if key == root or post["root_id"] == root}
            return {"order": list(posts), "posts": posts}


class HeaderReader:
    def __init__(self, stream):
        self.stream = stream
        self.terminated = False

    def readline(self, limit):
        line = self.stream.readline(limit)
        self.terminated = line in (b"\r\n", b"\n")
        return line


class DailyHandler(Handler):
    rbufsize = 0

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

    def log_error(self, *_):
        self.server.observe_connection("httpParseOrTimeouts")

    def reply(self, status, data, token=None):
        try:
            super().reply(status, data, token)
        except (BrokenPipeError, ConnectionResetError):
            # The signed-in app can cancel an in-flight read when signing out.
            # Only a complete, bodyless GET can be classified as a canceled read.
            if (self.command != "GET"
                    or self.headers.get_all("Content-Length", []) not in ([], ["0"])
                    or self.headers.get_all("Transfer-Encoding", [])
                    or self.server.fixture.actor(self.headers.get_all("Authorization", [])) != "a"):
                raise
            self.server.observe_connection("cancelledClientGetResponses")
            return False
        if self.command == "POST" and urlsplit(self.path).path == "/api/v4/users/logout" and status == 200:
            self.server.observe_connection("logoutResponses")
        return True

    def do_POST(self):
        path = urlsplit(self.path).path
        fixture = self.server.fixture
        auth = self.headers.get_all("Authorization", [])
        if path == "/__daily/arm":
            valid = (self.path == path and auth == [f"Bearer {fixture.arm_token}"]
                     and self.headers.get_all("Content-Length", []) in ([], ["0"])
                     and not self.headers.get_all("Transfer-Encoding", []))
            if not fixture.arm(valid):
                return self.reply(403, {})
            self.send_response(204)
            self.send_header("Connection", "close")
            self.end_headers()
            return
        if path != "/api/v4/posts":
            return super().do_POST()
        actor = fixture.actor(auth)
        allowed_phase = fixture.observe_post(actor)
        try:
            body = self.json_body()
        except (ValueError, OSError):
            body = None
        self.reply(*fixture.submit(actor, body, allowed_phase))

    def do_GET(self):
        path = urlsplit(self.path).path
        fixture = self.server.fixture
        actor = fixture.actor(self.headers.get_all("Authorization", []))
        if path == "/api/v4/websocket":
            if actor != "a":
                return self.reply(401, {})
            self.websocket()
        elif path.startswith("/api/v4/posts/") and path.endswith("/thread") and path.count("/") == 5:
            if not actor:
                return self.reply(401, {})
            page = fixture.thread_page(path.split("/")[4])
            if self.reply(200 if page else 404, page) and actor == "a" and page:
                with fixture.lock:
                    if fixture.answer and fixture.answer["id"] in page["posts"]:
                        fixture.answer_read_by_a = True
        else:
            super().do_GET()

    def read_exact(self, size):
        data = bytearray()
        while len(data) < size:
            chunk = self.rfile.read(size - len(data))
            if not chunk:
                raise EOFError
            data.extend(chunk)
        return bytes(data)

    def read_frame(self):
        flags, size = self.read_exact(2)
        opcode = flags & 15
        if flags not in (0x81, 0x88, 0x89, 0x8A) or not size & 128:
            raise ValueError("Unsupported fixture WebSocket frame.")
        size &= 127
        if size == 126 and opcode == 1:
            size, = unpack("!H", self.read_exact(2))
        if size > (4096 if opcode == 1 else 125):
            raise ValueError("Oversized fixture WebSocket frame.")
        mask = self.read_exact(4)
        return opcode, bytes(byte ^ mask[index % 4] for index, byte in enumerate(self.read_exact(size)))

    def write_frame(self, opcode, data):
        length = bytes([len(data)]) if len(data) < 126 else b"\x7e" + pack("!H", len(data))
        self.wfile.write(bytes([128 | opcode]) + length + data)

    def send_event(self, message):
        self.write_frame(1, json.dumps(message).encode())

    def websocket(self):
        fixture = self.server.fixture
        key = self.headers.get("Sec-WebSocket-Key", "")
        if (self.headers.get("Upgrade", "").lower() != "websocket"
                or self.headers.get("Sec-WebSocket-Version") != "13"
                or not key or len(key) != 24):
            return self.reply(400, {})
        accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
        self.protocol_version = "HTTP/1.1"
        self.send_response(101, "Switching Protocols")
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept.decode())
        self.end_headers()
        self.close_connection = True
        with fixture.lock:
            fixture.websocket_upgraded = True
        try:
            opcode, data = self.read_frame()
            challenge = {"seq": 1, "action": "authentication_challenge", "data": {"token": fixture.token_a}}
            if opcode != 1 or json.loads(data) != challenge:
                self.send_event({"seq_reply": 1, "status": "FAIL"})
                return
            self.send_event({"seq_reply": 1, "status": "OK"})
            with fixture.lock:
                fixture.websocket_authenticated = True
            sent_answer = False
            while not self.server.stopping.is_set():
                with fixture.lock:
                    answer = fixture.answer
                if answer and not sent_answer:
                    self.send_event({"event": "posted", "data": {"post": json.dumps(answer)},
                                     "broadcast": {"channel_id": fixture.channel}})
                    with fixture.lock:
                        fixture.answer_notified = True
                    sent_answer = True
                if select([self.connection], [], [], 0.1)[0]:
                    opcode, data = self.read_frame()
                    if opcode == 8:
                        self.write_frame(8, data)
                        return
                    if opcode == 9:
                        self.write_frame(10, data)
        except (EOFError, ConnectionError):
            return
        except (OSError, ValueError):
            self.server.observe_connection("webSocketReadOrProtocolErrors")


class DailyServer(ThreadingHTTPServer):
    daemon_threads = False

    def __init__(self):
        self.fixture = DailyFixture()
        self.stopping = Event()
        self.drained = False
        self.connections = Counter()
        super().__init__(("127.0.0.1", 0), DailyHandler)

    def handle_error(self, *_):
        self.observe_connection("handlerErrors")

    def observe_connection(self, name):
        with self.fixture.lock:
            self.connections[name] += 1

    def drain(self):
        """Call after producers have stopped and the accept loop has joined."""
        self.stopping.set()
        self.socket.setblocking(False)
        while True:
            try:
                request, address = self.get_request()
            except BlockingIOError:
                break
            self.process_request(request, address)
        self.server_close()
        self.drained = True

    def evidence(self):
        observation_errors = ("partialRequestLines", "incompleteRequestHeaders", "httpParseOrTimeouts", "handlerErrors",
                              "webSocketReadOrProtocolErrors")
        fixture = self.fixture
        with fixture.lock:
            checks = {
                "listenerDrained": self.drained, "armAttempts": fixture.arm_attempts, "armed": fixture.armed,
                "earlyMessagePostAttempts": fixture.early_posts,
                "clientMessagePostAttempts": fixture.counts["a"], "peerMessagePostAttempts": fixture.counts["b"],
                "unknownMessagePostAttempts": fixture.counts["unknown"],
                "rootStored": fixture.sent is not None, "replyStored": fixture.answer is not None,
                "webSocketUpgraded": fixture.websocket_upgraded,
                "webSocketAuthenticated": fixture.websocket_authenticated,
                "peerReplyEventEmitted": fixture.answer_notified, "clientReadReplyFromREST": fixture.answer_read_by_a,
                **{name: self.connections[name] for name in (*observation_errors,
                                                            "cancelledClientGetResponses", "logoutResponses")},
            }
            if (not self.drained or any(checks[name] for name in observation_errors)
                    or not fixture.armed or fixture.arm_attempts != 1 or fixture.counts != {"a": 1, "b": 1}
                    or not fixture.sent or not fixture.answer
                    or not fixture.answer_notified or not fixture.answer_read_by_a):
                raise DailyEvidenceError(checks)
        return {"sendArmedExactlyOnce": True, "clientMessagePostAttempts": 1, "peerMessagePostAttempts": 1,
                "exactReplyRoot": True, "peerReplyEventEmitted": True, "clientReadReplyFromREST": True}
