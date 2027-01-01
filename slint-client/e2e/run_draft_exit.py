"""Run one draft-exit case on a previously verified app in a disposable ARM64 VM.

Supply the verified driver with --draft-exit-preflight (including Quartz)
and the relay file from 17e2d5a. Take both expected binary SHA-256 values
from the verified artifact record. --summary writes one JSON line with the
verified result or the structured Close diagnostic. Exit 4 reports a failed
quick-exit timing check with separate recovery evidence. Run each --scenario
in a fresh VM. Use --scenario quit-channel --delayed-control separately.
Before confirming the environment, verify the disposable Mac console account,
Accessibility approval for the driver, and absence of Postroom sessions or
running instances. Use the UID and home from that separate confirmation.
This runner does not install software or grant permissions.
"""

import argparse
import contextlib
import hashlib
import json
import os
import platform
import plistlib
import pwd
import re
import shlex
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

import draft_exit_fixture


MODES = ("quit-channel", "quit-thread", "close-channel", "close-thread")
CLOSE_DIAGNOSTIC = {
    "outcome": "close_window_gone_process_alive",
    "windowPresent": False,
    "processTerminated": False,
    "relaunchAttempted": False,
}
PREFLIGHT_CHECKS = (
    "consoleSessionPresent", "consoleMatchesProcess", "approvedConsoleMatches",
    "accessibilityTrusted", "graphicsSessionMatchesConsole", "consoleAndAXReady",
)
DRIVER_FAILURE_STAGES = (
    "driver_setup", "fresh_profile", "relay_control", "launch", "process_identity",
    "sign_in", "draft_binding", "fixture_history", "open_editor", "baseline_write",
    "final_edit", "before_exit", "exit_action", "exit_wait", "exit_timing",
    "post_exit_readback", "relaunch", "reopened_readback", "sign_out",
)
EXIT_MILESTONE_KEYS = (
    "finalEditToEditorConfirmedMs", "finalEditToDiskCheckedMs", "finalEditToBeforeExitActionMs",
)
QUIT_KEY_MILESTONE_KEYS = (
    "finalEditToQuitFocusCheckedMs", "finalEditToQuitDownCreatedMs", "finalEditToQuitDownPostReturnedMs",
    "finalEditToQuitUpCreatedMs", "finalEditToQuitUpPostReturnedMs",
)
FIXTURE_ENV = {
    "MM_TEST_USER_A", "MM_TEST_PASSWORD_A", "MM_TEST_TOKEN_A", "MM_TEST_TOKEN_B", "MM_TEST_CHANNEL",
}
RELAY_SHA256 = "06657c934d1aa8be27ffabcbf9c555e3c900fb2ef8418cc901f13a7bbdec7a89"
FIXTURE_SCRIPT = Path(draft_exit_fixture.__file__).resolve()


class RunFailed(Exception):
    pass


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def verify_console(args):
    if not args.confirm_disposable_arm64_vm:
        raise RunFailed("Explicit confirmation of the disposable ARM64 VM is required.")
    if sys.platform != "darwin" or platform.machine() != "arm64":
        raise RunFailed("The runner requires an ARM64 macOS console.")
    uid = args.confirmed_uid
    if uid <= 0 or uid != os.getuid() or uid != os.geteuid() or uid != Path("/dev/console").stat().st_uid:
        raise RunFailed("The current console UID differs from the confirmed test UID.")
    home = args.confirmed_home
    if not home.is_absolute() or str(home) != pwd.getpwuid(uid).pw_dir or str(home) != os.environ.get("HOME"):
        raise RunFailed("The current home differs from the confirmed test home.")


def verified_executable(app, expected):
    plist = plistlib.loads((app / "Contents" / "Info.plist").read_bytes())
    name = plist.get("CFBundleExecutable")
    if (
        plist.get("CFBundleIdentifier") != "io.github.ivaseeq.postroom"
        or not isinstance(name, str)
        or name in ("", ".", "..")
        or Path(name).name != name
    ):
        raise RunFailed("The application bundle does not identify the expected Postroom executable.")
    binary_dir = app / "Contents" / "MacOS"
    executable = binary_dir / name
    if executable.resolve().parent != binary_dir or not executable.is_file() or not os.access(executable, os.X_OK):
        raise RunFailed("The application executable is unavailable inside its bundle.")
    if sha256(executable) != expected:
        raise RunFailed("The application executable digest differs from the expected SHA-256.")


def stop_process(process):
    if process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait(timeout=5)


@contextlib.contextmanager
def service(command):
    process = subprocess.Popen(
        command, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        yield process
    finally:
        stop_process(process)


def wait_ready(path, process):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RunFailed("A fixture service stopped before becoming ready.")
        if path.is_file():
            content = path.read_text(encoding="utf-8").strip()
            if content:
                return content
        time.sleep(0.025)
    raise RunFailed("A fixture service did not become ready.")


def loopback_port(value):
    if type(value) is not int or not 1024 <= value <= 65535:
        raise RunFailed("A fixture service supplied an invalid port.")
    return value


def console_environment(args):
    env = {name: os.environ[name] for name in ("PATH", "USER", "LOGNAME", "TMPDIR") if name in os.environ}
    env.update(
        HOME=str(args.confirmed_home),
        MM_TEST_DRAFT_EXIT_UID=str(args.confirmed_uid),
        MM_TEST_DRAFT_EXIT_HOME=str(args.confirmed_home),
    )
    return env


def verified_driver(args):
    if not args.driver.is_file() or not os.access(args.driver, os.X_OK):
        raise RunFailed("The prebuilt native driver is unavailable.")
    if sha256(args.driver) != args.expected_driver_sha256:
        raise RunFailed("The native driver digest differs from the expected SHA-256.")


def preflight(args):
    verify_console(args)
    verified_driver(args)
    result = subprocess.run(
        [args.driver, "--draft-exit-preflight"], env=console_environment(args),
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=15,
    )
    try:
        proof = json.loads(result.stdout)
    except ValueError:
        proof = None
    if (
        result.returncode
        or not isinstance(proof, dict)
        or not all(proof.get(key) is True for key in PREFLIGHT_CHECKS)
    ):
        raise RunFailed("Native preflight did not confirm the approved console, Quartz and Accessibility.")


def driver_environment(directory, upstream, relay, mode, args):
    env = console_environment(args)
    fixture_env = {}
    for line in (directory / "driver-env.sh").read_text(encoding="utf-8").splitlines():
        _, assignment = shlex.split(line)
        name, value = assignment.split("=", 1)
        if name in FIXTURE_ENV:
            fixture_env[name] = value
    if fixture_env.keys() != FIXTURE_ENV or not all(fixture_env.values()):
        raise RunFailed("The fixture did not supply the complete driver environment.")
    env.update(fixture_env)
    env.update(
        MM_TEST_URL=f"http://127.0.0.1:{relay}",
        MM_TEST_PEER_URL=f"http://127.0.0.1:{upstream}",
        MM_TEST_DRAFT_EXIT=mode,
        MM_TEST_DRAFT_EXIT_EXECUTABLE_SHA256=args.expected_executable_sha256,
    )
    if args.delayed_control:
        env["MM_TEST_DRAFT_EXIT_DELAY_CONTROL"] = "1"
    return env


def ordered_milestones(proof, keys, previous, end):
    observed = {}
    gap = False
    for key in keys:
        if key not in proof:
            gap = True
            continue
        value = proof[key]
        if gap or type(value) is not int or not previous <= value <= min(end, 2**31 - 1):
            return {}
        observed[key] = value
        previous = value
    return observed


def exit_milestones(proof, mode):
    end = proof.get("finalEditToExitActionMs", 2**31 - 1)
    if type(end) is not int:
        return {}
    observed = ordered_milestones(proof, EXIT_MILESTONE_KEYS, 0, end)
    before_action = observed.get("finalEditToBeforeExitActionMs")
    if mode == "quit-channel" and proof.get("delayedQuitControl") is not True and before_action is not None:
        observed.update(ordered_milestones(proof, QUIT_KEY_MILESTONE_KEYS, before_action, end))
        status = proof.get("processExitNoteStatus")
        note_key = "finalEditToProcessExitNoteMs"
        note = proof.get(note_key)
        # The independent observer may wake before or after AppKit reports the exit.
        if type(status) is int:
            if status in (0, 1) and note_key not in proof:
                observed["processExitNoteStatus"] = status
            elif status == 2 and type(note) is int and before_action <= note < 2**31:
                observed.update({"processExitNoteStatus": status, note_key: note})
    return observed


def driver_failure(output, mode, expected_sha):
    line = output.rstrip(b"\r\n").rsplit(b"\n", 1)[-1]
    if not line or len(line) > (960 if mode == "quit-channel" else 640):
        return None
    try:
        proof = json.loads(line)
    except (ValueError, UnicodeError):
        return None
    if (not isinstance(proof, dict) or proof.get("scenario") != mode
            or proof.get("failureStage") not in DRIVER_FAILURE_STAGES):
        return None
    report = {"scenario": mode, "failureStage": proof["failureStage"]}
    for pid_key, hash_key in (("oldPID", "executableSHA256"), ("newPID", "newExecutableSHA256")):
        if pid_key not in proof and hash_key not in proof:
            continue
        pid = proof.get(pid_key)
        if type(pid) is not int or not 0 < pid < 2**31 or proof.get(hash_key) != expected_sha:
            return None
        report.update({pid_key: pid, hash_key: expected_sha})
    if "newPID" in report and ("oldPID" not in report or report["newPID"] == report["oldPID"]):
        return None
    timing_keys = ("finalEditToExitActionMs", "finalEditToObservedProcessExitMs", "baselineStillOnDiskBeforeExitAction")
    if any(key in proof for key in timing_keys):
        action, observed, baseline = (proof.get(key) for key in timing_keys)
        if (type(action) is not int or type(observed) is not int
                or not 0 <= action <= observed < 2**31 or type(baseline) is not bool):
            return None
        report.update(zip(timing_keys, (action, observed, baseline)))
    report.update(exit_milestones(proof, mode))
    return report


def run_driver(args, mode, directory, env):
    verified_driver(args)
    command = [args.driver, args.app, directory / "scenario.json", directory / "screenshot.png"]
    try:
        result = subprocess.run(
            command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL, timeout=180, check=False,
        )
    except subprocess.TimeoutExpired:
        raise RunFailed("The native driver timed out. Check the disposable VM before retrying.") from None
    if result.returncode not in (0, 3, 4):
        if result.returncode == 1:
            failure = driver_failure(result.stdout, mode, args.expected_executable_sha256)
            if failure is not None:
                print(json.dumps({"outcome": "draft_exit_failure", **failure}), flush=True)
        raise RunFailed(f"The native driver exited with status {result.returncode}.")
    for line in reversed(result.stdout.splitlines()):
        try:
            proof = json.loads(line)
        except (ValueError, UnicodeError):
            continue
        if isinstance(proof, dict) and proof.get("scenario") == mode:
            break
    else:
        raise RunFailed("The native driver did not emit evidence for this case.")
    if result.returncode == 3:
        if mode not in ("close-channel", "close-thread") or any(
            type(proof.get(key)) is not type(value) or proof[key] != value
            for key, value in CLOSE_DIAGNOSTIC.items()
        ):
            raise RunFailed("The native driver did not emit the expected Close diagnostic.")
        if (
            proof.get("executableSHA256") != args.expected_executable_sha256
            or type(proof.get("oldPID")) is not int
            or proof["oldPID"] <= 0
            or "newPID" in proof
            or "newExecutableSHA256" in proof
        ):
            raise RunFailed("The Close diagnostic did not identify the approved process.")
        return 3, {
            "scenario": mode,
            "driverSHA256": args.expected_driver_sha256,
            "relaySHA256": RELAY_SHA256,
            "executableSHA256": proof["executableSHA256"],
            "oldPID": proof["oldPID"],
            **CLOSE_DIAGNOSTIC,
            **exit_milestones(proof, mode),
        }
    return result.returncode, summarize(proof, args, mode, result.returncode)


def summarize(proof, args, mode, status=0):
    counts = {
        "clientMessagePostAttempts": 0, "peerNewPosts": 0,
        "relayRejectedPostControlAttempts": 1,
    }
    required_true = ("exactDraftOnDiskAfterExit", "exactDraftRestored", "thirdChannelControlDetected")
    measures = ("oldPID", "newPID", "finalEditToExitActionMs", "finalEditToObservedProcessExitMs",
                "peerCheckedChannels")
    if (
        proof.get("executableSHA256") != args.expected_executable_sha256
        or proof.get("newExecutableSHA256") != args.expected_executable_sha256
        or proof.get("delayedQuitControl") is not args.delayed_control
        or not all(proof.get(key) is True for key in required_true)
        or not all(type(proof.get(key)) is int and proof[key] == value for key, value in counts.items())
        or not all(type(proof.get(key)) is int and proof[key] >= 0 for key in measures)
    ):
        raise RunFailed("Native driver evidence did not match the candidate or draft-exit criteria.")
    action = proof["finalEditToExitActionMs"]
    observed = proof["finalEditToObservedProcessExitMs"]
    baseline = proof.get("baselineStillOnDiskBeforeExitAction")
    quick = baseline is True and action < 80 and observed < 140
    expected_status = 0 if args.delayed_control or quick else 4
    if (
        min(proof["oldPID"], proof["newPID"]) <= 0
        or proof["oldPID"] == proof["newPID"]
        or observed < action
        or proof["peerCheckedChannels"] < 3
        or baseline is not (not args.delayed_control)
        or proof.get("quickExitConfirmed") is not quick
        or status != expected_status
    ):
        raise RunFailed("Native driver evidence did not establish the requested exit timing or process change.")
    return {
        "scenario": mode,
        "driverSHA256": args.expected_driver_sha256,
        "relaySHA256": RELAY_SHA256,
        **exit_milestones(proof, mode),
        **{key: proof[key] for key in (
            "executableSHA256", "newExecutableSHA256", "quickExitConfirmed", "delayedQuitControl",
            "baselineStillOnDiskBeforeExitAction", *required_true, *counts, *measures,
        )},
    }


def run_case(args, mode, root, relay_script):
    preflight(args)
    directory = root / "fixture"
    relay_ready = root / "relay-port"
    fixture_command = [sys.executable, "-I", FIXTURE_SCRIPT, "serve", directory]
    with service(fixture_command) as fixture:
        upstream = loopback_port(json.loads(wait_ready(directory / "ready.json", fixture))["port"])
        relay_command = [sys.executable, "-I", relay_script, str(upstream), relay_ready,
                         root / "outage", "--count-post-attempts"]
        with service(relay_command) as relay:
            relay_port = loopback_port(int(wait_ready(relay_ready, relay)))
            if upstream == relay_port:
                raise RunFailed("The relay and upstream did not supply distinct ports.")
            env = driver_environment(directory, upstream, relay_port, mode, args)
            verify_console(args)
            verified_executable(args.app, args.expected_executable_sha256)
            status, evidence = run_driver(args, mode, directory, env)
            try:
                witness = subprocess.run(
                    [sys.executable, "-I", FIXTURE_SCRIPT, "check", directory],
                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL, timeout=10,
                )
                upstream_ok = witness.returncode == 0 and fixture.poll() is None and relay.poll() is None
            except (OSError, subprocess.SubprocessError):
                upstream_ok = False
            if status == 0 and not upstream_ok:
                raise RunFailed("Independent upstream POST evidence failed.")
            evidence["upstreamPostCheckPassed"] = upstream_ok
            if status in (0, 4):
                evidence["ordinaryRecoveryConfirmed"] = upstream_ok
            if upstream_ok:
                evidence["upstreamClientMessagePostAttempts"] = 0
    return status, evidence


def run(args):
    if args.scenario not in MODES or (args.delayed_control and args.scenario != "quit-channel"):
        raise RunFailed("Choose one scenario. The delayed control requires quit-channel.")
    for label, digest in (
        ("application executable", args.expected_executable_sha256),
        ("native driver", args.expected_driver_sha256),
    ):
        if re.fullmatch(r"[a-fA-F0-9]{64}", digest) is None:
            raise RunFailed(f"A 64-digit expected {label} SHA-256 is required.")
    args.expected_executable_sha256 = args.expected_executable_sha256.lower()
    args.expected_driver_sha256 = args.expected_driver_sha256.lower()
    verify_console(args)
    args.app = args.app.resolve(strict=True)
    args.driver = args.driver.resolve(strict=True)
    verified_executable(args.app, args.expected_executable_sha256)
    verified_driver(args)
    relay_bytes = args.relay.read_bytes()
    if hashlib.sha256(relay_bytes).hexdigest() != RELAY_SHA256:
        raise RunFailed("The relay does not match the expected 17e2d5a version.")
    summary_fd = os.open(args.summary, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    with os.fdopen(summary_fd, "w", encoding="utf-8") as summary, tempfile.TemporaryDirectory(
        prefix="postroom-exit-",
    ) as scratch:
        relay_script = Path(scratch) / "loopback_gate.py"
        relay_script.write_bytes(relay_bytes)
        print(f"{args.scenario}: starting", flush=True)
        status, evidence = run_case(args, args.scenario, Path(scratch), relay_script)
        print(json.dumps(evidence, sort_keys=True), file=summary, flush=True)
        if status == 3:
            print(f"{args.scenario}: window closed while process remained alive", flush=True)
        elif status == 4:
            print(f"{args.scenario}: quick-exit timing failed; see recovery evidence", flush=True)
        else:
            print(f"{args.scenario}: native evidence and independent upstream check passed", flush=True)
        return status


def interrupt(_signal, _frame):
    raise KeyboardInterrupt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", type=Path, required=True)
    parser.add_argument("--driver", type=Path, required=True)
    parser.add_argument("--relay", type=Path, required=True)
    parser.add_argument("--expected-executable-sha256", required=True)
    parser.add_argument("--expected-driver-sha256", required=True)
    parser.add_argument("--summary", type=Path, required=True, help="New JSON Lines evidence file.")
    parser.add_argument("--scenario", choices=MODES, required=True, help="One case per fresh VM.")
    parser.add_argument("--delayed-control", action="store_true", help="Delay quit-channel until after the disk write.")
    parser.add_argument("--confirm-disposable-arm64-vm", action="store_true", required=True)
    parser.add_argument("--confirmed-uid", type=int, required=True)
    parser.add_argument("--confirmed-home", type=Path, required=True)
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, interrupt)
    try:
        sys.exit(run(args))
    except RunFailed as error:
        parser.exit(1, f"{error}\n")
    except KeyboardInterrupt:
        parser.exit(130, "Interrupted. Check the disposable VM before retrying.\n")
    except (OSError, ValueError, KeyError, TypeError, plistlib.InvalidFileException, subprocess.SubprocessError):
        parser.exit(1, "Could not read the candidate or complete the isolated fixture run.\n")


if __name__ == "__main__":
    main()
