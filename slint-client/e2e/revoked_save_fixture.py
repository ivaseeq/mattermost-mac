"""Synthetic member/owner server for the isolated native Save scenario."""

import base64
from collections import Counter
import hashlib
from http.server import ThreadingHTTPServer
import json
from select import select
import socket
from threading import Event
import time
from urllib.parse import urlsplit

from daily_ax_fixture import DailyFixture, DailyHandler, DailyServer
from draft_exit_fixture import CompleteRequestHandler, fixture_id
from seed import CHANNEL_AUTHOR_POST


class RevokedSaveFixture(DailyFixture):
    def __init__(self):
        super().__init__()
        self.channels[self.channel]["type"] = "P"
        self.channels[self.alternate]["type"] = "P"
        self.private_post, self.neighbor_post = self.root, fixture_id()
        self.private_file, self.neighbor_file = fixture_id(), fixture_id()
        self.neighbor_text = "Synthetic neighbor attachment"
        self.posts.pop(self.reply)
        self.posts[self.private_post]["user_id"] = self.peer["id"]
        self.posts[self.neighbor_post] = self.post(
            self.neighbor_post, self.alternate, self.neighbor_text, int(time.time() * 1000)
        )
        self.files = {}
        for post, file, name in (
            (self.private_post, self.private_file, "revoked.txt"),
            (self.neighbor_post, self.neighbor_file, "neighbor.txt"),
        ):
            payload = f"Synthetic Save probe {fixture_id()}\n".encode()
            info = dict(id=file, post_id=post, channel_id=self.posts[post]["channel_id"],
                        name=name, size=len(payload), mime_type="text/plain", delete_at=0)
            self.files[file] = (info, payload)
            self.posts[post].update(file_ids=[file], metadata={"files": [info]})
        self.probe_token = fixture_id()
        self.phase = "initial"
        self.revoked = False
        self.generation = 0
        self.active_ws = None
        self.authenticated = None
        self.ponged = None

    def create_post(self, *_args, **_kwargs):
        with self.lock:
            self.attempts += 1
        return 403, {}

    def cut(self):
        with self.lock:
            if (self.phase != "initial" or self.active_ws is None
                    or self.ponged != self.active_ws[0]):
                return False
            self.phase = "cut"
            _, connection = self.active_ws
            try:
                connection.shutdown(socket.SHUT_RDWR)
            except OSError:
                self.phase = "abort"
                return False
            return True

    def revoke(self, actor):
        with self.lock:
            if actor != "b" or self.phase != "cut" or self.active_ws is not None or self.revoked:
                return False
            self.revoked = True
            return True


class RevokedSaveHandler(DailyHandler):
    def do_POST(self):
        CompleteRequestHandler.do_POST(self)

    def do_DELETE(self):
        fixture = self.server.fixture
        path = f"/api/v4/channels/{fixture.channel}/members/{fixture.author['id']}"
        actor = fixture.actor(self.headers.get_all("Authorization", []))
        if self.path != path:
            return self.reply(404, {})
        return self.reply(200 if fixture.revoke(actor) else 403, {})

    def do_GET(self):
        fixture = self.server.fixture
        actor = fixture.actor(self.headers.get_all("Authorization", []))
        if not actor:
            return self.reply(401, {})
        path = urlsplit(self.path).path
        if path == "/api/v4/websocket":
            return self.websocket() if actor == "a" else self.reply(403, {})
        if path.startswith("/__postroom_fixture/"):
            return self.reply(404, {})
        user = fixture.author if actor == "a" else fixture.peer
        user_id, team = user["id"], fixture.team["id"]
        probe = self.headers.get_all("X-Postroom-Save-Probe", []) == [fixture.probe_token]
        with fixture.lock:
            hidden = actor == "a" and fixture.revoked
            channels = [room for room in fixture.channels if not hidden or room != fixture.channel]
            reconnected_request = hidden and not probe and fixture.authenticated == 2
        if path == "/api/v4/users/me/channels":
            if self.reply(200, [fixture.channels[room] for room in channels]) and reconnected_request:
                with fixture.lock:
                    if fixture.active_ws is not None and fixture.active_ws[0] == 2:
                        fixture.counts["freshDirectory"] += 1
            return
        if path == f"/api/v4/users/me/teams/{team}/channels/members":
            return self.reply(200, [self.member(room, actor, user_id) for room in channels])
        if path == f"/api/v4/users/{user_id}/teams/{team}/channels/categories":
            saved = fixture.catalogs[user_id]
            categories = [dict(row, channel_ids=[room for room in row["channel_ids"] if room in channels])
                          for row in saved["categories"]]
            return self.reply(200, dict(saved, categories=categories))
        for room in fixture.channels:
            if path == f"/api/v4/channels/{room}/members/{user_id}":
                return self.reply(200, self.member(room, actor, user_id)) if room in channels else self.reply(404, {})
            if room not in channels and (path == f"/api/v4/channels/{room}" or
                                         path.startswith(f"/api/v4/channels/{room}/")):
                return self.reply(403, {})
        for file, (info, payload) in fixture.files.items():
            file_path = f"/api/v4/files/{file}"
            post_path = f"/api/v4/posts/{info['post_id']}"
            if path in (file_path, file_path + "/info", post_path, post_path + "/info",
                        post_path + "/thread", post_path + "/files/info"):
                if info["channel_id"] not in channels:
                    if path == file_path and not probe:
                        with fixture.lock:
                            fixture.counts["revokedClientFileDenied"] += 1
                    return self.reply(403, {})
                if path == file_path:
                    if not probe and actor == "a":
                        with fixture.lock:
                            fixture.counts["privateBody" if file == fixture.private_file else "neighborBody"] += 1
                    return self.file_bytes(payload)
                if not probe and actor == "a" and file == fixture.neighbor_file:
                    with fixture.lock:
                        if path == file_path + "/info":
                            fixture.counts["neighborFileProof"] += 1
                        if path == post_path + "/info":
                            fixture.counts["neighborPostProof"] += 1
                if path == file_path + "/info":
                    return self.reply(200, info)
                if path == post_path + "/info":
                    return self.reply(200, {"channel_id": info["channel_id"], "team_id": team,
                                            "has_joined_channel": True})
                if path == post_path + "/files/info":
                    return self.reply(200, [info])
        return CompleteRequestHandler.do_GET(self)

    @staticmethod
    def member(room, actor, user_id):
        role = "channel_user channel_admin" if actor == "b" else "channel_user"
        return {"channel_id": room, "user_id": user_id, "roles": role}

    def file_bytes(self, payload):
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(payload)

    def websocket(self):
        fixture = self.server.fixture
        with fixture.lock:
            admitted = fixture.phase in ("initial", "reconnect") and fixture.active_ws is None
            if admitted:
                fixture.generation += 1
                generation = fixture.generation
                fixture.active_ws = (generation, self.connection)
        if not admitted:
            return self.reply(503, {})
        try:
            key = self.headers.get("Sec-WebSocket-Key", "")
            if (self.headers.get("Upgrade", "").lower() != "websocket" or
                    self.headers.get("Sec-WebSocket-Version") != "13" or len(key) != 24):
                return self.reply(400, {})
            accept = base64.b64encode(hashlib.sha1(
                (key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
            self.protocol_version = "HTTP/1.1"
            self.send_response(101, "Switching Protocols")
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", accept.decode())
            self.end_headers()
            self.close_connection = True
            opcode, data = self.read_frame()
            challenge = {"seq": 1, "action": "authentication_challenge", "data": {"token": fixture.token_a}}
            if opcode != 1 or json.loads(data) != challenge:
                return
            with fixture.lock:
                fixture.authenticated = generation
            self.send_event({"seq_reply": 1, "status": "OK"})
            ping = fixture_id().encode()
            self.write_frame(9, ping)
            # A client may send its own empty heartbeat before answering ours.
            while not self.server.stopping.is_set():
                if not select([self.connection], [], [], 0.1)[0]:
                    continue
                opcode, data = self.read_frame()
                if opcode == 10 and data == ping:
                    with fixture.lock:
                        fixture.ponged = generation
                elif opcode == 8:
                    self.write_frame(8, data)
                    return
                elif opcode == 9:
                    self.write_frame(10, data)
        except (OSError, EOFError):
            pass  # Socket closure is adjudicated by generation and Pong evidence.
        except ValueError:
            self.server.observe_connection("webSocketReadOrProtocolErrors")
        finally:
            with fixture.lock:
                if fixture.active_ws and fixture.active_ws[0] == generation:
                    fixture.active_ws = None


class RevokedSaveServer(DailyServer):
    def __init__(self):
        self.fixture = RevokedSaveFixture()
        self.connections = Counter()
        self.stopping = Event()
        self.drained = False
        ThreadingHTTPServer.__init__(self, ("127.0.0.1", 0), RevokedSaveHandler)
