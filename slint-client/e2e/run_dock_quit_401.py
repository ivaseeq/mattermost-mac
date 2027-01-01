"""Run a native Quit after 401 check on an approved disposable hosted ARM64 VM."""

import argparse
from contextlib import contextmanager
from http.client import HTTPConnection
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

from dock_quit_401_fixture import DRAIN, DockQuitFixture, DockQuitServer
from run_draft_exit import RunFailed, console_environment, loopback_port, preflight
from run_draft_exit import sha256, stop_process, verified_executable, wait_ready


HERE = Path(__file__).resolve().parent
HOSTED = {
    "GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
    "RUNNER_OS": "macOS", "RUNNER_ARCH": "ARM64",
}
HOOK = "        let args = CommandLine.arguments\n"
DOCK = "dock-quit-401"
COMMAND_Q = "command-quit-401"
BRANCH = '''        if args.dropFirst().first == "--{scenario}" {{
            guard args.count == 4 else {{
                throw E2EFailure("Expected the approved app and synthetic scenario.")
            }}
            try await runDockQuit401(URL(fileURLWithPath: args[2]), scenarioPath: args[3]{command_q})
            return
        }}
'''
STAGES = frozenset({
    b"setup", b"fresh_profile", b"launch", b"identity", b"login", b"channel", b"arm", b"refresh", b"held",
    b"edit", b"release", b"expiry", b"expiry_fixture", b"expiry_focus", b"expiry_editor", b"expiry_login",
    b"expiry_fixture_io", b"expiry_fixture_status", b"expiry_fixture_framing", b"expiry_fixture_json",
    b"expiry_fixture_releasing", b"expiry_fixture_unexpected", b"expiry_fixture_failed",
    b"expiry_fixture_stopped", b"expiry_fixture_hold_timeout", b"expiry_fixture_release_state",
    b"expiry_fixture_client_closed", b"expiry_fixture_write_error", b"expiry_ax_tree",
    b"expiry_draft_read", b"expiry_draft_bytes", b"expiry_warning",
    b"first_dock_quit", b"first_outcome", b"keep_editing", b"reauthenticate",
    b"review", b"restore", b"restored_disk", b"second_dock_quit", b"exit", b"disk", b"relaunch",
    b"reopened", b"reopened_dock_quit", b"reopened_exit", b"receipt",
    b"first_command_quit", b"second_command_quit", b"reopened_command_quit",
    b"first_quit_timeout", b"first_draft_not_preserved", b"first_quit_unclassified",
})
STAGE_PREFIX = b"POSTROOM_DOCK401_STAGE="
DOCK_AX_PREFIX = b"POSTROOM_DOCK401_AX="
DOCK_AX_STAGES = {b"first_dock_quit", b"second_dock_quit", b"reopened_dock_quit"}
DOCK_AX_CODES = frozenset(b"""
    environment candidate dock accessibility timeoutSetup foregroundChanged cancelled
    tileMissing tileURLUnavailable tileURLMismatch tileAmbiguous tileNotRunning tileSearchLimit
    menuAlreadyShown showMenuActionMissing showMenuRequested showMenuAccepted showMenuRejected showMenuOutcomeUnknown
    menuMissing menuAmbiguous menuIdentity tileChanged menuChanged
    menuPIDReadFailed menuOwnerMismatch menuRoleReadFailed menuRoleMismatch
    menuChildPIDReadFailed menuChildOwnerMismatch recheckMenuChildPIDReadFailed recheckMenuChildOwnerMismatch
    quitItemMissing quitItemAmbiguous quitItemParent quitItemDisabled quitItemChanged
    pressActionMissing pressRequested pressRejected pressOutcomeUnknown
""".split())
PID_RECORD = re.compile(rb"POSTROOM_DOCK401_(ORIGINAL|REOPENED)_PID=([1-9][0-9]{0,9})")
OUTCOMES = ("already_on_disk", "saved_during_quit", "held_restored")
COMMAND_OUTCOMES = {
    "already_on_disk": ("exact", "exact", "exited"),
    "saved_during_quit": ("absent", "exact", "exited"),
    "held_restored": ("absent", "absent", "warning"),
}
FIRST_QUIT_FIELDS = (
    (b"BEFORE", b"first_command_quit", {b"absent", b"exact", b"other"}),
    (b"QUIT", b"first_outcome", {b"warning", b"exited", b"timeout"}),
    (b"AFTER", b"first_outcome", {b"absent", b"exact", b"other"}),
)
FAILURES = (RunFailed, OSError, ValueError, TypeError, KeyError, AttributeError,
            RuntimeError, subprocess.SubprocessError)


class DockFailure(RunFailed):
    def __init__(self, stage, pids=(None, None), dock_ax=None, *, timed_out=False, first_quit=None):
        self.stage, self.pids, self.timed_out = stage, pids, timed_out
        self.dock_ax = dock_ax
        self.first_quit = first_quit
        self.drain_blocked = False
        self.drain_failed = False
        self.cleanup_failed = False
        super().__init__()

    def __str__(self):
        return self.report("Dock Quit")

    def report(self, action):
        outcome = "timed out" if self.timed_out else "failed"
        original, reopened = (pid if pid is not None else "unavailable" for pid in self.pids)
        report = f"{action} {outcome} at {self.stage} (verified PIDs: {original}, {reopened})."
        if self.dock_ax is not None:
            report += f" Dock AX: {self.dock_ax}."
        if self.first_quit is not None:
            before, quit_result, after = self.first_quit
            report += f" First Command-Q: before={before}, result={quit_result}, after={after}."
        if self.drain_blocked:
            report += " Fixture drain skipped because both verified app exits could not be confirmed."
        if self.drain_failed:
            report += " Fixture drain could not be confirmed."
        if self.cleanup_failed:
            report += " Fixture cleanup failed."
        return report


@contextmanager
def phase(stage, pids=(None, None)):
    try:
        yield
    except DockFailure:
        raise
    except FAILURES:
        raise DockFailure(stage, pids) from None


def prepare(path, scenario=DOCK):
    source = (HERE / "macos.swift").read_text(encoding="utf-8")
    if source.count(HOOK) != 1:
        raise RunFailed("The scratch driver's entry point changed.")
    fragments = [(HERE / name).read_text(encoding="utf-8") for name in ("dock_quit.swift", "dock_quit_401.swift")]
    branch = BRANCH.format(scenario=scenario, command_q=", commandQ: true" if scenario == COMMAND_Q else "")
    with path.open("x", encoding="utf-8") as output:
        output.write("\n".join([source.replace(HOOK, HOOK + branch), *fragments]))


def diagnostics(stderr):
    stage = "runner_driver_unreported"
    dock_ax = None
    pids = {b"ORIGINAL": set(), b"REOPENED": set()}
    if isinstance(stderr, bytes):
        for line in stderr.split(b"\n")[:-1]:
            line = line.removesuffix(b"\r")
            if line.startswith(STAGE_PREFIX) and (value := line.removeprefix(STAGE_PREFIX)) in STAGES:
                stage = value.decode("ascii")
                dock_ax = None
            elif (stage.encode("ascii") in DOCK_AX_STAGES and line.startswith(DOCK_AX_PREFIX)
                  and (value := line.removeprefix(DOCK_AX_PREFIX)) in DOCK_AX_CODES):
                dock_ax = value.decode("ascii")
            elif match := PID_RECORD.fullmatch(line):
                kind, raw_pid = match.groups()
                expected = "identity" if kind == b"ORIGINAL" else "relaunch"
                if stage == expected and 2 <= (pid := int(raw_pid)) < 2**31:
                    pids[kind].add(pid)
    return stage, tuple(next(iter(values)) if len(values) == 1 else None for values in pids.values()), dock_ax


def first_quit_diagnostics(stderr):
    stage = None
    fields = []
    if isinstance(stderr, bytes):
        for line in stderr.split(b"\n")[:-1]:
            line = line.removesuffix(b"\r")
            if line.startswith(STAGE_PREFIX):
                stage = line.removeprefix(STAGE_PREFIX)
            elif line.startswith(b"POSTROOM_DOCK401_FIRST_"):
                key, _, value = line.removeprefix(b"POSTROOM_DOCK401_FIRST_").partition(b"=")
                if len(fields) == len(FIRST_QUIT_FIELDS):
                    return None
                expected, scope, allowed = FIRST_QUIT_FIELDS[len(fields)]
                if key != expected or stage != scope or value not in allowed:
                    return None
                fields.append(value.decode("ascii"))
    if not fields:
        return None
    return tuple(fields + ["unavailable"] * (len(FIRST_QUIT_FIELDS) - len(fields)))


def run_driver(command, env):
    try:
        result = subprocess.run(
            command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, timeout=180, check=False,
        )
    except subprocess.TimeoutExpired as error:
        raise DockFailure(*diagnostics(error.stderr), timed_out=True,
                          first_quit=first_quit_diagnostics(error.stderr)) from None
    except FAILURES:
        raise DockFailure("runner_driver_launch") from None
    stage, pids, dock_ax = diagnostics(result.stderr)
    if result.returncode:
        first_quit = first_quit_diagnostics(result.stderr)
        raise DockFailure(stage, pids, dock_ax, timed_out=first_quit is not None and first_quit[1] == "timeout",
                          first_quit=first_quit)
    if stage != "receipt":
        raise DockFailure("runner_receipt_stage", pids)
    return result.stdout, pids


def validate_receipt(output, pids, expected_digest, scenario=DOCK):
    receipt = json.loads(output)
    old, new = pids
    if not isinstance(receipt, dict) or type(outcome := receipt.get("outcome")) is not str or outcome not in OUTCOMES:
        raise RunFailed("The driver receipt does not match the verified Quit scenario.")
    evidence = {
        "scenario": scenario, "executableSHA256": expected_digest,
        "oldPID": old, "newPID": new, "outcome": outcome,
        "quitVetoConfirmed": outcome == "held_restored", "exactFileAfterExit": True,
        "exactEditorAfterRelaunch": True, "oldPIDExited": True, "newPIDExited": True,
    }
    if scenario == COMMAND_Q:
        before, after, first_result = COMMAND_OUTCOMES[outcome]
        evidence.update(draftBeforeFirstQuit=before, draftAfterFirstQuit=after, firstQuitResult=first_result,
                        freshLoginInNewPID=outcome != "held_restored")
    if (old is None or new is None or old == new
            or any(type(receipt.get(key)) is not type(value) or receipt[key] != value
                   for key, value in evidence.items())):
        raise RunFailed("The driver receipt does not match the verified Quit scenario.")
    evidence["fileAlreadyWrittenBeforeFirstQuit"] = outcome == "already_on_disk"
    evidence["explicitRestoreAfterKeepEditing"] = outcome == "held_restored"
    return evidence


def write_json(path, data):
    with path.open("x", encoding="utf-8") as output:
        json.dump(data, output, sort_keys=True)
        output.write("\n")


def write_atomic(path, data):
    temp = path.with_suffix(".tmp")
    write_json(temp, data)
    temp.rename(path)


def serve_fixture(directory):
    directory.mkdir(mode=0o700)
    fixture = DockQuitFixture()
    with DockQuitServer(fixture) as server:
        write_json(directory / "scenario.json", fixture.scenario())
        write_atomic(directory / "ready.json", {
            "port": server.server_port, "runID": fixture.run_id, "control": fixture.control_token,
            "userID": fixture.author["id"], "login": fixture.author["username"], "password": fixture.password,
        })
        server.serve_forever()
        write_atomic(directory / "final.json", server.drain())


def fixture_ready(directory, process):
    ready = json.loads(wait_ready(directory / "ready.json", process))
    loopback_port(ready["port"])
    for key in ("runID", "control", "userID"):
        if re.fullmatch(r"[a-f0-9]{26}", ready[key]) is None:
            raise RunFailed("Invalid disposable fixture identity.")
    if ready["login"] != "fixture-author" or re.fullmatch(r"[a-f0-9]{32}", ready["password"]) is None:
        raise RunFailed("Invalid disposable fixture account.")
    return ready


def pids_exited(pids):
    old, new = pids
    if old is None or new is None or old == new:
        return False
    for pid in pids:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            continue
        return False
    return True


def drain_fixture(directory, process, ready, pids):
    with phase("runner_app_exit", pids):
        if not pids_exited(pids):
            raise RunFailed("Both verified app processes must exit before drain.")
    with phase("runner_server_drain", pids):
        connection = HTTPConnection("127.0.0.1", ready["port"], timeout=5)
        try:
            connection.request("POST", DRAIN, b"", {"Authorization": f"Bearer {ready['control']}"})
            response = connection.getresponse()
            if response.status != 202:
                raise RunFailed("The fixture declined to drain.")
        finally:
            connection.close()
        if process.wait(timeout=15) != 0:
            raise RunFailed("The fixture stopped without confirming the drain.")
        final = json.loads((directory / "final.json").read_text(encoding="utf-8"))
        if (final.get("runID") != ready["runID"] or type(final.get("messagePostAttempts")) is not int
                or final["messagePostAttempts"] != 0):
            raise RunFailed("The completed fixture did not confirm zero message POSTs.")


def run_isolated(args, app, directory, scenario=DOCK):
    pids = (None, None)
    ready = None
    failure = None
    with phase("runner_fixture"):
        fixture = subprocess.Popen(
            [sys.executable, "-B", Path(__file__).resolve(), "_fixture", directory],
            env=console_environment(args), stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
    try:
        with phase("runner_fixture"):
            ready = fixture_ready(directory, fixture)
            env = console_environment(args) | HOSTED | {
                "MM_TEST_URL": f"http://127.0.0.1:{ready['port']}/",
                "MM_TEST_USER_A": ready["login"], "MM_TEST_PASSWORD_A": ready["password"],
                "MM_TEST_DOCK401_CONTROL_TOKEN": ready["control"], "MM_TEST_DOCK401_USER_ID": ready["userID"],
                "MM_TEST_DRAFT_EXIT_EXECUTABLE_SHA256": args.expected_executable_sha256,
            }
        output, pids = run_driver([args.driver, f"--{scenario}", app, directory / "scenario.json"], env)
        with phase("runner_receipt", pids):
            proof = validate_receipt(output, pids, args.expected_executable_sha256, scenario)
    except DockFailure as error:
        failure = error
        pids = error.pids
    try:
        if ready is not None:
            drain_fixture(directory, fixture, ready, pids)
    except DockFailure as error:
        if failure is None:
            failure = error
        elif error.stage == "runner_app_exit":
            failure.drain_blocked = True
        else:
            failure.drain_failed = True
    finally:
        try:
            stop_process(fixture)
        except FAILURES:
            if failure is None:
                failure = DockFailure("runner_fixture_cleanup", pids)
            else:
                failure.cleanup_failed = True
    if failure is not None:
        raise failure
    return dict(proof, messagePostAttempts=0)


def run(args, scenario=DOCK):
    with phase("runner_preflight"):
        if any(os.environ.get(key) != value for key, value in HOSTED.items()):
            raise RunFailed("Use the disposable GitHub-hosted macOS ARM64 job.")
        if re.fullmatch(r"[a-f0-9]{40}", args.source_sha) is None:
            raise RunFailed("Expected a complete source SHA.")
        for digest in (args.expected_archive_sha256, args.expected_executable_sha256, args.expected_driver_sha256):
            if re.fullmatch(r"[a-f0-9]{64}", digest) is None:
                raise RunFailed("Expected approved lowercase SHA-256 digests.")
        args.driver = args.driver.resolve(strict=True)
        preflight(args)
        if sha256(args.archive) != args.expected_archive_sha256:
            raise RunFailed("The archive differs from the approved package.")

    with tempfile.TemporaryDirectory(prefix="postroom-dock401-") as root:
        scratch = Path(root)
        with phase("runner_package"):
            subprocess.run(
                ["/usr/bin/ditto", "-x", "-k", args.archive.resolve(), scratch],
                check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30,
            )
            app = (scratch / "Postroom.app").resolve(strict=True)
            if app.parent != scratch.resolve():
                raise RunFailed("The approved app was not extracted into scratch.")
            verified_executable(app, args.expected_executable_sha256)
            subprocess.run(
                ["/usr/bin/codesign", "--verify", "--deep", "--strict", app],
                check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=20,
            )
        proof = run_isolated(args, app, scratch / "fixture", scenario)
        proof.update(sourceSHA=args.source_sha, archiveSHA256=args.expected_archive_sha256,
                     driverSHA256=args.expected_driver_sha256)
        with phase("runner_summary", (proof["oldPID"], proof["newPID"])):
            write_json(args.summary, proof)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    prepare_parser = commands.add_parser("prepare")
    prepare_parser.add_argument("scratch_source", type=Path)
    prepare_parser.add_argument("--command-q", action="store_true", help="Prepare the Command-Q after 401 driver.")
    commands.add_parser("_fixture", help=argparse.SUPPRESS).add_argument("directory", type=Path)
    native = commands.add_parser("run")
    native.add_argument("--command-q", action="store_true", help="Distinguish a saved draft from a Quit veto and Restore.")
    for option in ("archive", "driver", "summary", "confirmed-home"):
        native.add_argument(f"--{option}", type=Path, required=True)
    for artifact in ("archive", "driver", "executable"):
        native.add_argument(f"--expected-{artifact}-sha256", required=True)
    native.add_argument("--source-sha", required=True)
    native.add_argument("--confirmed-uid", type=int, required=True)
    native.add_argument("--confirm-disposable-arm64-vm", action="store_true", required=True)
    args = parser.parse_args()
    scenario = COMMAND_Q if getattr(args, "command_q", False) else DOCK
    action = "Command-Q" if scenario == COMMAND_Q else "Dock Quit"
    os.umask(0o077)
    try:
        if args.command == "prepare":
            with phase("runner_prepare"):
                prepare(args.scratch_source, scenario)
        elif args.command == "_fixture":
            with phase("runner_fixture"):
                serve_fixture(args.directory)
        else:
            run(args, scenario)
    except DockFailure as error:
        parser.exit(1, f"{error.report(action)}\n")
    except FAILURES:
        parser.exit(1, f"{DockFailure('runner_unreported').report(action)}\n")


if __name__ == "__main__":
    main()
