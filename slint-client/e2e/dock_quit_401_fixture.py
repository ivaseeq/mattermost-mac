"""Disposable loopback expiry fixture for a Dock Quit acceptance driver.

Arm and release are empty POSTs to /__dock401/arm and /__dock401/release.
Read /__dock401/state while waiting for "held". All three routes require
the bearer from control-token. The HTTP barrier does not pause the writer
or guarantee that an edit is still in the UI queue.

After verifying the app process has exited, the driver sends an empty
authenticated POST to /__dock401/drain. HTTP 202 acknowledges the request.
Only a successful fixture exit and matching final.json establish the final
messagePostAttempts count. The live state is provisional.
"""

import argparse
import json
import os
from pathlib import Path
import shlex
import threading
from http.server import ThreadingHTTPServer
from urllib.parse import urlsplit

from draft_exit_fixture import Fixture, Handler, fixture_id


ARM = "/__dock401/arm"
RELEASE = "/__dock401/release"
STATE = "/__dock401/state"
DRAIN = "/__dock401/drain"
TEAMS = "/api/v4/users/me/teams"
LOGIN = "/api/v4/users/login"
POSTS = "/api/v4/posts"
HOLD_SECONDS = 20


class DockQuitFixture(Fixture):
    def __init__(self):
        super().__init__()
        self.control_token = fixture_id()
        self.expiring_token = self.token_a
        self.renewed_token = fixture_id()
        self.phase = "waiting_for_login"
        self.expiry_failure = None
        self.unblock = threading.Event()

    def control_transition(self, path):
        with self.lock:
            if path == ARM and self.phase == "ready":
                self.phase = "armed"
                return True
            if path == RELEASE and self.phase == "held":
                self.phase = "releasing"
                self.unblock.set()
                return True
            return False

    def stop(self):
        with self.lock:
            if self.phase in {"held", "releasing"}:
                self.phase = "failed"
                self.expiry_failure = "stopped"
            self.unblock.set()

    def reject_message_post(self):
        with self.lock:
            self.attempts += 1
            self.unexpected += 1


class DockQuitHandler(Handler):
    def handle(self):
        try:
            super().handle()
        finally:
            if not getattr(self, "raw_requestline", b"").endswith(b"\n"):
                self.server.incomplete.set()

    def log_error(self, *_):
        self.server.incomplete.set()

    def control_authorized(self):
        return (
            self.headers.get_all("Authorization", []) == [f"Bearer {self.server.fixture.control_token}"]
            and self.headers.get_all("Content-Length", []) in ([], ["0"])
            and not self.headers.get_all("Transfer-Encoding", [])
        )

    def do_GET(self):
        fixture = self.server.fixture
        if self.path == STATE:
            if not self.control_authorized():
                return self.reply(403, {})
            with fixture.lock:
                snapshot = {"phase": fixture.phase, "messagePostAttempts": fixture.attempts,
                            "expiryFailure": fixture.expiry_failure}
            return self.reply(200, snapshot)

        with fixture.lock:
            hold = (
                self.path == TEAMS
                and self.headers.get_all("Authorization", []) == [f"Bearer {fixture.expiring_token}"]
                and fixture.phase == "armed"
            )
            if hold:
                fixture.phase = "held"
        if not hold:
            if self.renewed_token_before_login():
                return self.reply(401, {})
            return super().do_GET()

        released = fixture.unblock.wait(HOLD_SECONDS)
        with fixture.lock:
            if not released or fixture.phase != "releasing":
                fixture.phase = "failed"
                if fixture.expiry_failure is None:
                    fixture.expiry_failure = "release_state" if released else "hold_timeout"
                return self.reply(503, {})
            try:
                self.reply(401, {})
            except OSError as error:
                fixture.phase = "failed"
                if isinstance(error, (BrokenPipeError, ConnectionResetError)):
                    fixture.expiry_failure = "client_closed"
                else:
                    fixture.expiry_failure = "write_error"
                return
            fixture.token_a = fixture.renewed_token
            fixture.phase = "expired"

    def renewed_token_before_login(self):
        fixture = self.server.fixture
        with fixture.lock:
            return (
                self.headers.get_all("Authorization", []) == [f"Bearer {fixture.renewed_token}"]
                and fixture.phase != "reauthenticated"
            )

    def do_POST(self):
        fixture = self.server.fixture
        if urlsplit(self.path).path == POSTS:
            fixture.reject_message_post()
            return self.reply(403, {})

        if self.path == DRAIN:
            if not self.control_authorized():
                return self.reply(403, {})
            if not self.server.request_drain():
                return self.reply(409, {})
            self.send_response(202)
            self.send_header("Content-Length", "0")
            self.end_headers()
            self.server.shutdown()
            return

        if self.path in {ARM, RELEASE}:
            if not self.control_authorized():
                return self.reply(403, {})
            if not fixture.control_transition(self.path):
                return self.reply(409, {})
            self.send_response(204)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        if self.path != LOGIN:
            if self.renewed_token_before_login():
                return self.reply(401, {})
            return super().do_POST()
        try:
            body = self.json_body()
        except (ValueError, OSError):
            return self.reply(400, {})
        if body != {"login_id": fixture.author["username"], "password": fixture.password}:
            return self.reply(401, {})
        with fixture.lock:
            if fixture.phase == "waiting_for_login":
                self.reply(200, fixture.author, fixture.expiring_token)
                fixture.phase = "ready"
            elif fixture.phase == "expired":
                self.reply(200, fixture.author, fixture.renewed_token)
                fixture.phase = "reauthenticated"
            else:
                self.reply(409, {})


class DockQuitServer(ThreadingHTTPServer):
    daemon_threads = False

    def __init__(self, fixture):
        self.fixture = fixture
        self.incomplete = threading.Event()
        self.drain_requested = False
        super().__init__(("127.0.0.1", 0), DockQuitHandler)

    def request_drain(self):
        with self.fixture.lock:
            if self.drain_requested:
                return False
            self.drain_requested = True
            return True

    def handle_error(self, *_):
        self.incomplete.set()

    def drain(self):
        if not self.drain_requested:
            raise OSError("Dock Quit fixture did not receive a drain request.")
        # The listener may still have queued connections after serve_forever exits.
        # Close it and join every handler before taking the final count.
        try:
            self.socket.setblocking(False)
            while True:
                try:
                    request, address = self.get_request()
                except BlockingIOError:
                    break
                self.process_request(request, address)
        finally:
            self.server_close()
        if self.incomplete.is_set():
            raise OSError("Dock Quit fixture did not observe every request.")
        stats = self.fixture.stats()
        return {"runID": stats["runID"], "messagePostAttempts": stats["attempts"]}

    def server_close(self):
        self.fixture.stop()
        super().server_close()


def serve(directory):
    directory.mkdir(mode=0o700)
    fixture = DockQuitFixture()
    with DockQuitServer(fixture) as server:
        (directory / "scenario.json").write_text(json.dumps(fixture.scenario()), encoding="utf-8")
        (directory / "control-token").write_text(fixture.control_token, encoding="ascii")
        env = {
            "MM_TEST_URL": f"http://127.0.0.1:{server.server_port}",
            "MM_TEST_USER_A": fixture.author["username"],
            "MM_TEST_PASSWORD_A": fixture.password,
            "MM_TEST_TOKEN_B": fixture.token_b,
        }
        (directory / "driver-env.sh").write_text(
            "".join(f"export {name}={shlex.quote(value)}\n" for name, value in env.items()),
            encoding="utf-8",
        )
        with (directory / "ready.tmp").open("x", encoding="utf-8") as ready:
            json.dump({"port": server.server_port, "runID": fixture.run_id}, ready)
        (directory / "ready.tmp").rename(directory / "ready.json")
        server.serve_forever()
        final = server.drain()
        with (directory / "final.tmp").open("x", encoding="utf-8") as output:
            json.dump(final, output)
        (directory / "final.tmp").rename(directory / "final.json")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    os.umask(0o077)
    try:
        serve(args.directory)
    except (KeyboardInterrupt, OSError, ValueError):
        parser.exit(1, "Could not complete the disposable Dock Quit fixture.\n")
