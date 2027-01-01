"""Prepare or run the revoked native Save scenario in one disposable hosted ARM64 VM."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from http.client import HTTPConnection, HTTPException
import json
import os
from pathlib import Path
import re
import stat
import sys
import tempfile
from threading import Event, Thread
import time

from revoked_save_fixture import RevokedSaveServer
from run_daily_ax import DAILY_DRIVER_STAGES, DailyFailure, failure_phase, run_driver
from run_draft_exit import RunFailed, console_environment, preflight, verified_executable


HERE = Path(__file__).resolve().parent
HOSTED = {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
          "RUNNER_OS": "macOS", "RUNNER_ARCH": "ARM64"}
STAGES = DAILY_DRIVER_STAGES | frozenset(b"""
    revoked_save_private_panel revoked_save_middle revoked_save_accept_stale
    revoked_save_neighbor_open revoked_save_neighbor_panel revoked_save_neighbor_file
""".split())
HOOK = '        if layoutOnly {\n'
ANCHOR = '''        _ = try await ui.wait("seeded channel history") {
            $0.displays("The launch checklist is in this channel. Can you take the smoke tests?")
        }
'''
BRANCH = r'''
        if dailyAXOnly {
            guard let candidate = draftExitCandidate, let initialProcess else {
                throw E2EFailure("Missing verified Save process.")
            }
            let root = try required("MM_TEST_REVOKED_SAVE_ROOT")
            let runnerScratch = try required("RUNNER_TEMP")
            func verifySaveProcess() throws {
                guard activeGraphicsSessionMatchesConsole(), AXIsProcessTrusted(),
                      try candidate.verify(running).pid == initialProcess.pid, ui.pid == initialProcess.pid,
                      NSWorkspace.shared.frontmostApplication?.processIdentifier == ui.pid else {
                    throw E2EFailure("The verified Save process lost identity or focus.")
                }
            }
            try await ui.exerciseRevokedSave(scenario: scenario, root: root, runnerScratch: runnerScratch,
                                             searchNames: searchNames, verify: verifySaveProcess)
            dailyStage(.quit)
            try verifySaveProcess()
            try ui.key(12, flags: .maskCommand)
            _ = try await until("the verified Save process exited", seconds: 15) {
                running.isTerminated ? true : nil
            }
            let proof: [String: Any] = [
                "scenario": "revoked-save", "pid": initialProcess.pid,
                "executableSHA256": initialProcess.sha256, "stalePanelAccepted": true,
                "neighborPanelAccepted": true, "pidTerminated": true,
            ]
            print(String(decoding: try JSONSerialization.data(withJSONObject: proof), as: UTF8.self))
            dailyStage(.complete)
            return
        }
'''


def prepare(path):
    source = (HERE / "macos.swift").read_text(encoding="utf-8")
    anchor = ANCHOR + HOOK
    if source.count(anchor) != 1:
        raise RunFailed("The scratch Save driver's entry point changed.")
    with path.open("x", encoding="utf-8") as output:
        output.write(source.replace(anchor, ANCHOR + BRANCH + HOOK))
        for name in ("revoked_save_paths.swift", "revoked_save.swift"):
            output.write("\n" + (HERE / name).read_text(encoding="utf-8"))


def request(server, method, path, token):
    connection = HTTPConnection("127.0.0.1", server.server_port, timeout=3)
    try:
        connection.request(method, path, headers={
            "Authorization": f"Bearer {token}",
            "X-Postroom-Save-Probe": server.fixture.probe_token,
        })
        response = connection.getresponse()
        return response.status, response.read()
    except (OSError, HTTPException):
        raise RunFailed("The direct loopback access probe did not complete.") from None
    finally:
        connection.close()


def wait_for(predicate, stopped, timeout, stage):
    deadline = time.monotonic() + timeout
    while not stopped.is_set() and time.monotonic() < deadline:
        if predicate():
            return
        stopped.wait(0.025)
    raise RunFailed(stage)


def check_access(server, after):
    fixture = server.fixture
    channel = f"/api/v4/channels/{fixture.channel}"
    private_file = f"/api/v4/files/{fixture.private_file}"
    private_post = f"/api/v4/posts/{fixture.private_post}"
    membership = f"{channel}/members/{fixture.author['id']}"
    expected = (404, 403, 403, 403, 403) if after else (200,) * 5
    paths = (membership, private_file, private_file + "/info", private_post, private_post + "/info")
    if tuple(request(server, "GET", path, fixture.token_a)[0] for path in paths) != expected:
        raise RunFailed("The participant did not receive the exact private membership, file and post statuses.")
    if after:
        status, post = request(server, "GET", private_post, fixture.token_b)
        post = json.loads(post)
        if (request(server, "GET", private_file, fixture.token_b) != (200, fixture.files[fixture.private_file][1])
                or status != 200 or not isinstance(post, dict) or post.get("id") != fixture.private_post):
            raise RunFailed("The owner could not read the same private file and post after revocation.")
        neighbor = f"/api/v4/files/{fixture.neighbor_file}"
        if request(server, "GET", neighbor, fixture.token_a) != (200, fixture.files[fixture.neighbor_file][1]):
            raise RunFailed("The participant lost the authorized neighboring file.")


def revoke_during_save(server, root, stopped):
    fixture = server.fixture
    check_access(server, after=False)

    def open_and_ready():
        with fixture.lock:
            one_live = (fixture.generation == 1 and fixture.active_ws is not None and fixture.ponged == 1)
        marker = root / "save-open"
        return one_live and marker.is_file() and marker.read_bytes() == b"open\n"

    wait_for(open_and_ready, stopped, 90, "The open Save panel and first authenticated WebSocket were not observed.")
    if not fixture.cut():
        raise RunFailed("The verified WebSocket could not be cut.")
    wait_for(lambda: fixture.active_ws is None, stopped, 4, "The first WebSocket did not disconnect.")
    path = f"/api/v4/channels/{fixture.channel}/members/{fixture.author['id']}"
    if request(server, "DELETE", path, fixture.token_b)[0] != 200:
        raise RunFailed("The owner did not revoke the synthetic participant.")
    with fixture.lock:
        fixture.phase = "reconnect"

    def recovered():
        with fixture.lock:
            return (fixture.generation == 2 and fixture.active_ws is not None and fixture.ponged == 2
                    and fixture.counts["freshDirectory"] > 0)

    wait_for(recovered, stopped, 14, "A fresh authenticated WebSocket and participant directory were not observed.")
    check_access(server, after=True)
    ready = root / "save-denied.tmp"
    ready.write_bytes(b"denied\n")
    with fixture.lock:
        if fixture.generation != 2 or fixture.active_ws is None or fixture.active_ws[0] != 2:
            raise RunFailed("The reconnected WebSocket changed before the denial was confirmed.")
        ready.rename(root / "save-denied")


def validate_receipt(raw, digest, pid):
    expected = {"scenario": "revoked-save", "pid": pid, "executableSHA256": digest,
                "stalePanelAccepted": True, "neighborPanelAccepted": True, "pidTerminated": True}
    received = json.loads(raw)
    if (type(pid) is not int or pid <= 0 or not isinstance(received, dict) or received.keys() != expected.keys()
            or any(type(received[key]) is not type(value) or received[key] != value for key, value in expected.items())):
        raise RunFailed("The driver did not return the exact Save receipt.")
    return expected


def verify_output(server, output):
    fixture = server.fixture
    neighbor = output / "neighbor.txt"
    witness = output / "fixture-directory-witness.txt"
    if (sorted(p.name for p in output.iterdir()) != ["fixture-directory-witness.txt", "neighbor.txt"]
            or not stat.S_ISREG(witness.lstat().st_mode) or witness.read_bytes() != b"Synthetic scratch witness\n"
            or not stat.S_ISREG(neighbor.lstat().st_mode)
            or neighbor.read_bytes() != fixture.files[fixture.neighbor_file][1]):
        raise RunFailed("The scratch directory did not contain just the exact authorized result and witness.")
    if (not server.drained or any(server.connections[name] for name in server.observation_errors)
            or fixture.attempts or fixture.generation != 2 or not fixture.revoked
            or fixture.counts["privateBody"] or fixture.counts["neighborBody"] != 1
            or fixture.counts["neighborFileProof"] < 1 or fixture.counts["neighborPostProof"] < 1):
        raise RunFailed("The drained server did not confirm the Save and posting invariants.")


def run(args):
    with failure_phase("runner_preflight"):
        if any(os.environ.get(key) != value for key, value in HOSTED.items()):
            raise RunFailed("Use the disposable GitHub-hosted macOS ARM64 job.")
        if any(not re.fullmatch(r"[a-f0-9]{64}", value)
               for value in (args.expected_executable_sha256, args.expected_driver_sha256)):
            raise RunFailed("Expected approved lowercase SHA-256 digests.")
        args.driver = args.driver.resolve(strict=True)
        args.app = args.app.resolve(strict=True)
        scratch = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
        if (not args.app.is_relative_to(scratch) or not args.driver.is_relative_to(scratch)
                or not args.summary.parent.resolve(strict=True).is_relative_to(scratch)):
            raise RunFailed("The app, driver and report must be inside the hosted VM scratch directory.")
        preflight(args)
        verified_executable(args.app, args.expected_executable_sha256)

    with tempfile.TemporaryDirectory(prefix="postroom-revoked-save-", dir=scratch) as temp:
        root = Path(temp).resolve()
        output = root / "output"
        output.mkdir(mode=0o700)
        (output / "fixture-directory-witness.txt").write_bytes(b"Synthetic scratch witness\n")
        server = RevokedSaveServer()
        fixture = server.fixture
        scenario = root / "scenario.json"
        scenario.write_text(json.dumps(fixture.scenario()), encoding="utf-8")
        env = console_environment(args) | HOSTED | {
            "RUNNER_TEMP": str(scratch),
            "MM_TEST_URL": f"http://127.0.0.1:{server.server_port}/",
            "MM_TEST_USER_A": fixture.author["username"],
            "MM_TEST_PASSWORD_A": fixture.password,
            "MM_TEST_TOKEN_A": fixture.token_a,
            "MM_TEST_TOKEN_B": fixture.token_b,
            "MM_TEST_DAILY_ARM_TOKEN": fixture.arm_token,
            "MM_TEST_DAILY_EXECUTABLE_SHA256": args.expected_executable_sha256,
            "MM_TEST_REVOKED_SAVE_ROOT": str(root),
        }
        stopped = Event()
        worker = Thread(target=server.serve_forever)
        worker.start()
        try:
            with ThreadPoolExecutor(max_workers=1) as controls:
                step = controls.submit(revoke_during_save, server, root, stopped)
                try:
                    raw, pid = run_driver([args.driver, args.app, scenario, "--daily-ax-only"], env, stages=STAGES)
                except DailyFailure:
                    if step.done() and step.exception() is not None:
                        print("The fixture sequence did not complete.", file=sys.stderr)
                    raise
                finally:
                    stopped.set()
                with failure_phase("runner_revoked_save_access", pid):
                    step.result()
        finally:
            with failure_phase("runner_revoked_save_drain"):
                server.shutdown()
                worker.join()
                server.drain()

        with failure_phase("runner_revoked_save_evidence", pid):
            proof = validate_receipt(raw, args.expected_executable_sha256, pid)
            verify_output(server, output)
            proof.update(driverSHA256=args.expected_driver_sha256, staleSaveNoFile=True,
                         exactNeighborBytes=True, privateFileAndPostDenied=True,
                         reconnectedWebSocket=True, messagePostAttempts=0)
        with args.summary.open("x", encoding="utf-8") as report:
            json.dump(proof, report, sort_keys=True)
            report.write("\n")


def main():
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
        if args.command == "prepare":
            prepare(args.scratch_source)
        else:
            run(args)
    except RunFailed as error:
        parser.exit(1, str(error) + "\n")
    except (OSError, ValueError, KeyError):
        parser.exit(1, "Revoked Save fixture setup or execution failed.\n")


if __name__ == "__main__":
    main()
