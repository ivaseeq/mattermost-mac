"""Prepare and run one isolated lost-ACK thread recovery check on hosted ARM64."""

import argparse
from contextlib import contextmanager, ExitStack
import json
import os
from pathlib import Path
import re
import tempfile
from threading import Thread

from outbox_thread_fixture import OutboxFixture, OutboxServer, RelayHandler, UpstreamHandler, verify
from run_daily_ax import DAILY_DRIVER_STAGES, failure_phase, run_driver
from run_draft_exit import RunFailed, console_environment, preflight, verified_executable


HERE = Path(__file__).resolve().parent
STAGES = DAILY_DRIVER_STAGES | frozenset(b"""
    outbox_thread_open outbox_thread_send outbox_thread_ack_lost outbox_thread_new_edit
    outbox_thread_pending_on_disk outbox_thread_reopen outbox_thread_restored
""".split())
PROOF = dict(scenario="outbox-thread", pendingSurvivedFirstQuit=True, confirmedWithoutRetry=True,
             newerDraftRestored=True, sameReplyReadIndependently=True)
HOOK = "        let composer: AXUIElement\n"
PEER = "        if reconnect || draftExit != nil {\n"
BRANCH = """        if dailyAXOnly {
            guard let actors = dailyActors, let origin = initialProcess, let candidate = draftExitCandidate,
                  let armToken = dailyArmToken else { throw E2EFailure("Missing outbox prerequisites.") }
            try await verifyOutboxThread(app: app, configuration: configuration, running: running,
                candidate: candidate, original: origin, ui: ui, peer: peer, scenario: scenario,
                author: actors.author, peerID: actors.peer, armToken: armToken, base: base,
                searchNames: searchNames, serverNames: serverNames,
                rootID: try required("MM_TEST_OUTBOX_ROOT"), rootText: try required("MM_TEST_OUTBOX_ROOT_TEXT"),
                directory: URL(fileURLWithPath: try required("MM_TEST_OUTBOX_DIR"), isDirectory: true))
            dailyStage(.complete)
            return
        }
"""


def prepare(path):
    source = (HERE / "macos.swift").read_text(encoding="utf-8")
    if source.count(HOOK) != 1 or source.count(PEER) != 1:
        raise RunFailed("The pinned outbox driver boundary changed.")
    source = source.replace(PEER, "        if reconnect || draftExit != nil || dailyAXOnly {\n")
    with path.open("x", encoding="utf-8") as file:
        file.write(source.replace(HOOK, BRANCH + HOOK))
        for name in ("reply_focus.swift", "outbox_thread.swift"):
            file.write("\n" + (HERE / name).read_text(encoding="utf-8"))


@contextmanager
def serving(server):
    with server:
        worker = Thread(target=server.serve_forever)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join()
            server.drain()


def receipt(output, pid, digest):
    value = json.loads(output)
    if not isinstance(value, dict):
        raise RunFailed("Malformed outbox receipt.")
    expected = dict(PROOF, oldPID=pid, executableSHA256=digest)
    if (type(pid) is not int or pid <= 0 or value.keys() != expected.keys() | {"newPID"}
            or type(value["newPID"]) is not int or value["newPID"] <= 0 or value["newPID"] == pid
            or any(type(value[key]) is not type(item) or value[key] != item for key, item in expected.items())):
        raise RunFailed("Missing verified outbox recovery evidence.")
    return value


def run(args):
    hosted = {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
              "RUNNER_OS": "macOS", "RUNNER_ARCH": "ARM64"}
    with failure_phase("runner_preflight"):
        if any(os.environ.get(key) != value for key, value in hosted.items()):
            raise RunFailed("Expected a disposable hosted macOS ARM64 VM.")
        if any(not re.fullmatch(r"[0-9a-f]{64}", digest)
               for digest in (args.expected_executable_sha256, args.expected_driver_sha256)):
            raise RunFailed("Expected approved SHA-256 digests.")
        args.driver = args.driver.resolve(strict=True)
        args.app = args.app.resolve(strict=True)
        preflight(args)
        verified_executable(args.app, args.expected_executable_sha256)
    with tempfile.TemporaryDirectory(prefix="postroom-outbox-thread-") as private:
        directory = Path(private).resolve()
        fixture = OutboxFixture(directory)
        scenario = directory / "scenario.json"
        scenario.write_text(json.dumps(fixture.scenario()), encoding="utf-8")
        with ExitStack() as stack:
            upstream = stack.enter_context(serving(OutboxServer(fixture, UpstreamHandler)))
            relay = stack.enter_context(serving(OutboxServer(fixture, RelayHandler, upstream.server_port)))
            env = console_environment(args) | hosted | {
                "MM_TEST_URL": f"http://127.0.0.1:{relay.server_port}/",
                "MM_TEST_PEER_URL": f"http://127.0.0.1:{upstream.server_port}/",
                "MM_TEST_USER_A": fixture.author["username"], "MM_TEST_PASSWORD_A": fixture.password,
                "MM_TEST_TOKEN_A": fixture.token_a, "MM_TEST_TOKEN_B": fixture.token_b,
                "MM_TEST_OUTBOX_DIR": str(directory), "MM_TEST_OUTBOX_ROOT": fixture.root,
                "MM_TEST_OUTBOX_ROOT_TEXT": fixture.posts[fixture.root]["message"],
                "MM_TEST_DAILY_ARM_TOKEN": fixture.arm_token,
                "MM_TEST_DAILY_EXECUTABLE_SHA256": args.expected_executable_sha256,
            }
            output, pid = run_driver([args.driver, args.app, scenario, "--daily-ax-only"], env, stages=STAGES)
            with failure_phase("runner_receipt", pid):
                proof = receipt(output, pid, args.expected_executable_sha256)
        with failure_phase("runner_server_evidence", pid):
            verify(upstream, relay)
            proof.update(clientMessagePostAttempts=1, driverSHA256=args.expected_driver_sha256)
        with args.summary.open("x", encoding="utf-8") as file:
            json.dump(proof, file, sort_keys=True)
            file.write("\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("prepare").add_argument("scratch_source", type=Path)
    native = commands.add_parser("run")
    for option in ("app", "driver", "summary", "confirmed-home"):
        native.add_argument(f"--{option}", type=Path, required=True)
    for artifact in ("driver", "executable"):
        native.add_argument(f"--expected-{artifact}-sha256", required=True)
    native.add_argument("--confirmed-uid", type=int, required=True)
    native.add_argument("--confirm-disposable-arm64-vm", action="store_true", required=True)
    args = parser.parse_args()
    os.umask(0o077)
    try:
        prepare(args.scratch_source) if args.command == "prepare" else run(args)
    except (OSError, ValueError, RunFailed) as error:
        parser.exit(1, (str(error) if isinstance(error, RunFailed) else "Outbox fixture setup failed.") + "\n")
