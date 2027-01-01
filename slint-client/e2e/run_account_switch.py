"""Run the native two-installation account switch in a fresh ARM64 test VM."""

import argparse
from collections import Counter
from contextlib import contextmanager, ExitStack
from copy import deepcopy
from dataclasses import dataclass
from http.client import HTTPConnection
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from threading import Lock, Thread
from urllib.parse import urlsplit

from draft_exit_fixture import CompleteRequestHandler, Fixture
from offline_switch import WebSocketOutage, serve_websocket
from run_draft_exit import RunFailed, console_environment, preflight, sha256, verified_executable


HERE = Path(__file__).resolve().parent
HOOK = '        let args = CommandLine.arguments\n'
BRANCH = '''        if args.dropFirst().first == "--account-switch" {
            guard args.count == 4 else {
                throw E2EFailure("Expected the approved app and synthetic scenario.")
            }
            try await runAccountSwitch(URL(fileURLWithPath: args[2]), scenarioPath: args[3])
            return
        }
'''


def prepare(output):
    source = (HERE / "macos.swift").read_text()
    if source.count(HOOK) != 1:
        raise RunFailed("The scratch driver's entry point changed.")
    with output.open("x", encoding="utf-8") as file:
        file.write(source.replace(HOOK, HOOK + BRANCH) + "\n" + (HERE / "account_switch.swift").read_text())


def twin_installations():
    a, b = Fixture(), Fixture()
    for name in ("team", "author", "peer", "channels", "channel", "alternate", "control", "root", "reply", "posts"):
        setattr(b, name, deepcopy(getattr(a, name)))
    b.catalogs = {user["id"]: b.catalog(user["id"]) for user in (b.author, b.peer)}
    a.posts[a.root]["message"] = "Seeded root from installation A"
    b.posts[b.root]["message"] = "Seeded root from installation B"
    return a, b


class SwitchHandler(CompleteRequestHandler):
    def setup(self):
        if self.server.outage is not None:
            self.rbufsize = 0
        super().setup()

    def outage_authorized(self):
        return self.headers.get_all("Authorization", []) == [f"Bearer {self.server.fixture.token_a}"]

    def check_origin(self):
        values = self.headers.get_all("Authorization", [])
        if values and (not self.outage_authorized()
                       or (self.command == "POST" and urlsplit(self.path).path == "/api/v4/users/login")):
            self.server.observe_connection("invalidOriginRequests")

    def reply(self, status, data, token=None):
        try:
            super().reply(status, data, token)
        except (BrokenPipeError, ConnectionResetError):
            if (not self.server.track_post_headers or self.command != "GET" or not self.outage_authorized()
                    or self.headers.get_all("Content-Length", []) not in ([], ["0"])
                    or self.headers.get_all("Transfer-Encoding", [])):
                raise
            self.server.observe_connection("cancelledClientGetResponses")

    def do_GET(self):
        self.check_origin()
        outage = self.server.outage
        if outage is not None and self.path in ("/api/v4/websocket", "/__switch/status"):
            if not self.outage_authorized():
                return self.reply(401, {})
            if self.path == "/__switch/status":
                return self.reply(200, outage.status())
            return serve_websocket(self, outage, self.server.fixture.token_a)
        super().do_GET()

    def do_POST(self):
        if self.server.track_post_headers and urlsplit(self.path).path == "/api/v4/posts":
            self.server.observe_post_headers()
        self.check_origin()
        outage = self.server.outage
        if outage is not None and self.path in ("/__switch/cut", "/__switch/restore"):
            if not self.outage_authorized():
                return self.reply(401, {})
            if (self.headers.get_all("Content-Length", []) not in ([], ["0"])
                    or self.headers.get_all("Transfer-Encoding", [])):
                return self.reply(400, {})
            changed = outage.cut() if self.path == "/__switch/cut" else outage.restore()
            if not changed:
                return self.reply(409, {})
            self.send_response(204)
            self.send_header("Connection", "close")
            self.end_headers()
            return
        super().do_POST()

    def log_error(self, *_):
        self.server.observe_connection("httpParseOrTimeouts")


class SwitchServer(ThreadingHTTPServer):
    daemon_threads = False
    observation_errors = ("invalidOriginRequests", "partialRequestLines", "incompleteRequestHeaders",
                          "httpParseOrTimeouts", "handlerErrors", "webSocketProtocolErrors")

    def __init__(self, fixture, offline=False, *, track_post_headers=False):
        self.fixture = fixture
        self.outage = WebSocketOutage() if offline else None
        self.track_post_headers = offline or track_post_headers
        self.post_header_attempts = 0
        self.connections = Counter()
        self.observation_lock = Lock()
        self.drained = False
        super().__init__(("127.0.0.1", 0), SwitchHandler)

    def observe_post_headers(self):
        with self.observation_lock:
            self.post_header_attempts += 1

    def observe_connection(self, name):
        with self.observation_lock:
            self.connections[name] += 1

    def handle_error(self, *_):
        self.observe_connection("handlerErrors")

    def drain(self):
        # The verified app has exited. Include completed TCP connections still
        # waiting in the OS backlog, then join all HTTP handlers on close.
        if self.outage is not None:
            self.outage.stop()
        self.socket.setblocking(False)
        while True:
            try:
                request, address = self.get_request()
            except BlockingIOError:
                break
            self.process_request(request, address)
        self.server_close()
        self.drained = True


@contextmanager
def installation(fixture, offline=False, *, track_post_headers=False):
    server = SwitchServer(fixture, offline, track_post_headers=track_post_headers)
    worker = Thread(target=server.serve_forever)
    worker.start()
    try:
        yield server
    finally:
        server.shutdown()
        worker.join()
        server.drain()


def post_control(server):
    connection = HTTPConnection("127.0.0.1", server.server_port, timeout=5)
    try:
        connection.request("POST", "/api/v4/posts", b"")
        reply = connection.getresponse()
        reply.read()
        if reply.status != 401 or server.fixture.stats()["attempts"] != 1:
            raise RunFailed("The synthetic POST control was not counted.")
    finally:
        connection.close()


def snapshot(server):
    fixture = server.fixture
    return fixture.stats(), deepcopy(fixture.posts)


def post_checks(server, baseline):
    previous_stats, previous_posts = baseline
    stats, posts = snapshot(server)
    with server.observation_lock:
        checks = {
            "listenerDrained": server.drained,
            "postHeaderAttempts": server.post_header_attempts,
            "postAttempts": stats["attempts"], "anonymousPostAttempts": stats["anonymous"],
            "acceptedControlPosts": stats["controls"], "unexpectedPostAttempts": stats["unexpected"],
            "baselineCanaryValid": (previous_stats["attempts"] == 1 and previous_stats["anonymous"] == 1
                                    and previous_stats["unexpected"] == 0),
            "postStatsUnchanged": stats == previous_stats,
            "postHistoryUnchanged": posts == previous_posts,
            **{name: server.connections[name] for name in (*server.observation_errors,
                                                          "cancelledClientGetResponses")},
        }
    checks["zeroClientPostsConfirmed"] = (
        (not server.track_post_headers or (checks["listenerDrained"] and checks["postHeaderAttempts"] == 1))
        and not any(checks[name] for name in server.observation_errors)
        and checks["baselineCanaryValid"] and checks["postStatsUnchanged"] and checks["postHistoryUnchanged"]
    )
    return checks


def zero_posts(server, baseline):
    if not post_checks(server, baseline)["zeroClientPostsConfirmed"]:
        raise RunFailed("Unexpected request, changed post history or incomplete observation.")
    return 0


OFFLINE_STAGE_PREFIX = b"POSTROOM_OFFLINE_SWITCH_STAGE="
OFFLINE_PID_RECORD = re.compile(rb"POSTROOM_OFFLINE_SWITCH_VERIFIED_PID=([1-9][0-9]{0,9})")
OFFLINE_DRIVER_STAGES = frozenset({
    b"setup", b"fresh_profile", b"launch", b"identity",
    b"login_a", b"editor_a", b"baseline_a", b"open_add", b"login_b", b"editor_b", b"baseline_b",
    b"prepare_a", b"initial_pong", b"cut",
    b"offline_edit_a_find", b"offline_edit_a_focus", b"offline_edit_a_write", b"offline_edit_a_readback",
    b"switch_b", b"editor_b_offline", b"edit_b",
    b"restore", b"return_a", b"returned_a_editor", b"restored_pong",
    b"pre_quit_identity", b"quit_action", b"quit_wait", b"disk_readback", b"receipt",
})
RUNNER_FAILURES = (RunFailed, OSError, ValueError, RuntimeError, TypeError, KeyError,
                   AttributeError, subprocess.SubprocessError)


class OfflineSwitchFailure(RunFailed):
    def __init__(self, stage, pid=None, *, timed_out=False, checks=None):
        self.stage = stage
        self.pid = pid
        self.timed_out = timed_out
        self.drain_failed = False
        self.checks = checks
        super().__init__()

    def __str__(self):
        outcome = "timed out" if self.timed_out else "failed"
        pid = self.pid if self.pid is not None else "unavailable"
        drain = " Server drain also failed." if self.drain_failed else ""
        evidence = f" Fixture checks: {json.dumps(self.checks, sort_keys=True)}." if self.checks else ""
        return f"Offline switch {outcome} at {self.stage} (verified PID: {pid}).{drain}{evidence}"


def offline_driver_diagnostics(stderr):
    stage = "runner_driver_unreported"
    pids = set()
    if isinstance(stderr, bytes):
        complete, ending, _ = stderr.rpartition(b"\n")
        if ending:
            for line in complete.split(b"\n"):
                marker = line.removesuffix(b"\r")
                if marker.startswith(OFFLINE_STAGE_PREFIX):
                    value = marker.removeprefix(OFFLINE_STAGE_PREFIX)
                    if value in OFFLINE_DRIVER_STAGES:
                        stage = value.decode("ascii")
                elif stage == "identity":
                    match = OFFLINE_PID_RECORD.fullmatch(marker)
                    if match and (pid := int(match[1])) < 2**31:
                        pids.add(pid)
    return stage, next(iter(pids)) if len(pids) == 1 else None


@dataclass
class OfflineProcess:
    pid: int | None = None


@contextmanager
def switch_installations(offline):
    if not offline:
        with ExitStack() as stack:
            yield stack, None
        return

    stack = ExitStack()
    identity = OfflineProcess()
    try:
        yield stack, identity
    except BaseException as primary:
        try:
            stack.close()
        except RUNNER_FAILURES:
            if isinstance(primary, OfflineSwitchFailure):
                primary.drain_failed = True
        raise
    else:
        try:
            stack.close()
        except RUNNER_FAILURES:
            raise OfflineSwitchFailure("runner_server_drain", identity.pid) from None


def run_offline_driver(command, env):
    try:
        result = subprocess.run(
            command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, timeout=180,
        )
    except subprocess.TimeoutExpired as error:
        raise OfflineSwitchFailure(*offline_driver_diagnostics(error.stderr), timed_out=True) from None
    except RUNNER_FAILURES:
        raise OfflineSwitchFailure("runner_driver_launch") from None
    stage, pid = offline_driver_diagnostics(result.stderr)
    if result.returncode:
        raise OfflineSwitchFailure(stage, pid)
    return result.stdout, pid


def account_switch_receipt(output, expected):
    proof = json.loads(output)
    if (proof.get("outcome") != "accountsRestoredAndQuit"
            or proof.get("executableSHA256") != expected
            or type(proof.get("pid")) is not int or proof["pid"] <= 0):
        raise RunFailed("The driver returned no matching process and draft evidence.")
    return proof


def offline_driver_proof(proof):
    flags = ("wsCutConfirmed", "wsRestoreAcknowledged", "wsRestoredBeforeQuit")
    drafts = proof.get("exactDraftFilesAfterQuit")
    if (any(proof.get(key) is not True for key in flags)
            or not isinstance(drafts, list) or len(drafts) != 2 or any(value is not True for value in drafts)):
        raise RunFailed("The driver did not confirm both drafts and WebSocket recovery before Quit.")
    keys = ("outcome", "pid", "executableSHA256", *flags, "exactDraftFilesAfterQuit")
    return {key: proof[key] for key in keys}


def run(args):
    offline = os.environ.get("POSTROOM_OFFLINE_SWITCH") == "1"
    if offline and any(os.environ.get(key) != value for key, value in {
        "GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
        "RUNNER_OS": "macOS", "RUNNER_ARCH": "ARM64",
    }.items()):
        raise RunFailed("The WebSocket outage smoke requires the disposable GitHub-hosted ARM64 VM.")
    if re.fullmatch(r"[a-f0-9]{40}", args.source_sha) is None:
        raise RunFailed("Expected the full candidate SHA from the approved artifact record.")
    for value in (args.expected_archive_sha256, args.expected_executable_sha256, args.expected_driver_sha256):
        if re.fullmatch(r"[a-f0-9]{64}", value) is None:
            raise RunFailed("Expected approved lowercase SHA-256 digests.")
    args.driver = args.driver.resolve(strict=True)
    preflight(args)
    if sha256(args.archive) != args.expected_archive_sha256:
        raise RunFailed("The archive differs from the approved package.")
    with tempfile.TemporaryDirectory(prefix="postroom-switch-") as root:
        scratch = Path(root)
        subprocess.run(["/usr/bin/ditto", "-x", "-k", args.archive.resolve(), scratch],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30)
        app = (scratch / "Postroom.app").resolve(strict=True)
        if app.parent != scratch.resolve():
            raise RunFailed("The approved app was not extracted into scratch.")
        verified_executable(app, args.expected_executable_sha256)
        subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", app],
                       check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=20)

        a, b = twin_installations()
        scenario = a.scenario()
        scenario.update(sent=a.posts[a.root]["message"], reply=b.posts[b.root]["message"])
        path = scratch / "scenario.json"
        path.write_text(json.dumps(scenario))
        with switch_installations(offline) as (stack, identity):
            left = stack.enter_context(installation(a, offline))
            right = stack.enter_context(installation(b, track_post_headers=offline))
            for server in (left, right):
                post_control(server)
            baselines = [snapshot(server) for server in (left, right)]
            preflight(args)
            env = console_environment(args)
            env.update(
                MM_TEST_SWITCH_A=f"http://127.0.0.1:{left.server_port}/",
                MM_TEST_SWITCH_B=f"http://127.0.0.1:{right.server_port}/",
                MM_TEST_SWITCH_LOGIN=a.author["username"],
                MM_TEST_SWITCH_USER_ID=a.author["id"],
                MM_TEST_SWITCH_PASSWORD_A=a.password,
                MM_TEST_SWITCH_PASSWORD_B=b.password,
                MM_TEST_DRAFT_EXIT_EXECUTABLE_SHA256=args.expected_executable_sha256,
            )
            if offline:
                env.update(POSTROOM_OFFLINE_SWITCH="1", MM_TEST_SWITCH_TOKEN_A=a.token_a)
            command = [args.driver, "--account-switch", app, path]
            if offline:
                output, identity.pid = run_offline_driver(command, env)
                try:
                    proof = offline_driver_proof(account_switch_receipt(output, args.expected_executable_sha256))
                except RUNNER_FAILURES:
                    raise OfflineSwitchFailure("runner_receipt", identity.pid) from None
            else:
                result = subprocess.run(
                    command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL, timeout=180,
                )
                if result.returncode:
                    raise RunFailed("The approved native driver did not complete the account-switch scenario.")
                proof = account_switch_receipt(result.stdout, args.expected_executable_sha256)
        if offline:
            try:
                checks = {name: post_checks(server, baseline)
                          for name, server, baseline in zip(("A", "B"), (left, right), baselines)}
                checks["webSocketA"] = left.outage.evidence_checks()
            except RUNNER_FAILURES:
                raise OfflineSwitchFailure("runner_server_evidence", identity.pid) from None
            if (not all(checks[name]["zeroClientPostsConfirmed"] for name in ("A", "B"))
                    or not all(checks["webSocketA"].values())):
                raise OfflineSwitchFailure("runner_server_evidence", identity.pid, checks=checks)
            proof.update(webSocketCutConfirmed=True, webSocketRestoredWithPong=True)
            attempts = [0, 0]
        else:
            attempts = [zero_posts(server, baseline) for server, baseline in zip((left, right), baselines)]
        proof.update(sourceSHA=args.source_sha, archiveSHA256=args.expected_archive_sha256,
                     driverSHA256=args.expected_driver_sha256, clientMessagePostAttempts=attempts)
        with args.summary.open("x", encoding="utf-8") as output:
            json.dump(proof, output, sort_keys=True)
            output.write("\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("prepare").add_argument("scratch_source", type=Path)
    native = commands.add_parser("run")
    native.add_argument("--source-sha", required=True)
    for option in ("archive", "driver", "summary", "confirmed-home"):
        native.add_argument(f"--{option}", type=Path, required=True)
    for artifact in ("archive", "driver", "executable"):
        native.add_argument(f"--expected-{artifact}-sha256", required=True)
    native.add_argument("--confirmed-uid", type=int, required=True)
    native.add_argument("--confirm-disposable-arm64-vm", action="store_true", required=True)
    args = parser.parse_args()
    os.umask(0o077)
    try:
        if args.command == "prepare":
            prepare(args.scratch_source)
        else:
            run(args)
    except RunFailed as error:
        parser.exit(1, f"{error}\n")
    except (OSError, ValueError, TypeError, KeyError, AttributeError, subprocess.SubprocessError):
        parser.exit(1, "Could not verify or complete the disposable account-switch run.\n")


if __name__ == "__main__":
    main()
