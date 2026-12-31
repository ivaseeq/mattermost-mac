"""Run the native two-installation account switch in a fresh ARM64 test VM."""

import argparse
from contextlib import contextmanager, ExitStack
from copy import deepcopy
from http.client import HTTPConnection
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from threading import Thread
from urllib.parse import urlsplit

from draft_exit_fixture import Fixture, Handler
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


class SwitchHandler(Handler):
    def check_origin(self):
        values = self.headers.get_all("Authorization", [])
        fixture = self.server.fixture
        if values and values != [f"Bearer {fixture.token_a}"]:
            self.server.invalid = True
        if self.command == "POST" and urlsplit(self.path).path == "/api/v4/users/login" and values:
            self.server.invalid = True

    def do_GET(self):
        self.check_origin()
        super().do_GET()

    def do_POST(self):
        self.check_origin()
        super().do_POST()

    def log_error(self, *_):
        self.server.invalid = True


class SwitchServer(ThreadingHTTPServer):
    daemon_threads = False

    def __init__(self, fixture):
        self.fixture = fixture
        self.invalid = False
        super().__init__(("127.0.0.1", 0), SwitchHandler)

    def handle_error(self, *_):
        self.invalid = True

    def drain(self):
        # The verified app has exited. Include completed TCP connections still
        # waiting in the OS backlog, then join all HTTP handlers on close.
        self.socket.setblocking(False)
        while True:
            try:
                request, address = self.get_request()
            except BlockingIOError:
                break
            self.process_request(request, address)
        self.server_close()


@contextmanager
def installation(fixture):
    server = SwitchServer(fixture)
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


def zero_posts(server, baseline):
    previous, _ = baseline
    if (server.invalid or previous["attempts"] != 1 or previous["anonymous"] != 1
            or previous["unexpected"] != 0 or snapshot(server) != baseline):
        raise RunFailed("Unexpected request, changed post history or incomplete observation.")
    return 0


def run(args):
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
        with ExitStack() as stack:
            left, right = [stack.enter_context(installation(fixture)) for fixture in (a, b)]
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
            result = subprocess.run(
                [args.driver, "--account-switch", app, path], env=env,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=180,
            )
            if result.returncode:
                raise RunFailed("The approved native driver did not complete the account-switch scenario.")
            proof = json.loads(result.stdout)
            if (proof.get("outcome") != "accountsRestoredAndQuit"
                    or proof.get("executableSHA256") != args.expected_executable_sha256
                    or type(proof.get("pid")) is not int or proof["pid"] <= 0):
                raise RunFailed("The driver returned no matching process and draft evidence.")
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
