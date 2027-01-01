"""Run one native AX send/reply smoke on an already approved hosted ARM64 VM."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from threading import Thread

from daily_ax_fixture import DAILY_EVIDENCE_EXPECTED, DailyEvidenceError, DailyServer
from run_draft_exit import RunFailed, console_environment, preflight, verified_executable


DAILY_STAGE_PREFIX = b"POSTROOM_DAILY_STAGE="
DAILY_PID_RECORD = re.compile(rb"POSTROOM_DAILY_VERIFIED_PID=([1-9][0-9]{0,9})")
# Raw values of MacOSE2E.DailyStage. No other driver content is reported.
DAILY_DRIVER_STAGES = frozenset({
    b"setup", b"fixture", b"package", b"profile", b"launch", b"identity", b"login", b"workspace",
    b"channel_search", b"channel_search_baseline", b"channel_search_tree_unavailable",
    b"channel_search_input_missing", b"channel_search_ambiguous", b"channel_search_focus",
    b"channel_search_write", b"channel_search_readback", b"channel_search_filter",
    b"channel_search_target", b"channel_search_press", b"channel_history",
    b"return_probe_mode", b"return_probe_mode_missing",
    b"return_probe_mode_ambiguous", b"return_probe_mode_not_ready", b"return_probe_mode_wrong", b"return_probe_editor",
    b"return_probe_focus", b"return_probe_ax_set", b"return_probe_readback", b"return_probe_caret",
    b"return_probe_key", b"return_probe_newline", b"return_probe_post_check", b"prepare_send", b"arm", b"send",
    b"root_readback", b"thread_opener", b"thread_panel", b"peer_reply", b"reply_visible",
    b"server_readback", b"sign_out", b"quit", b"complete",
})


class DailyFailure(RunFailed):
    pass


def driver_diagnostics(stderr, stages=DAILY_DRIVER_STAGES):
    stage = "runner_driver_unreported"
    pids = set()
    if isinstance(stderr, bytes):
        complete, ending, _ = stderr.rpartition(b"\n")
        if ending:
            for line in complete.split(b"\n"):
                marker = line.removesuffix(b"\r")
                if marker.startswith(DAILY_STAGE_PREFIX):
                    value = marker.removeprefix(DAILY_STAGE_PREFIX)
                    if value in stages:
                        stage = value.decode("ascii")
                elif stage == "identity":
                    match = DAILY_PID_RECORD.fullmatch(marker)
                    if match and (pid := int(match[1])) < 2**31:
                        pids.add(pid)
    return stage, next(iter(pids)) if len(pids) == 1 else None


def diagnostic_failure(stage, pid=None, *, timed_out=False):
    outcome = "timed out" if timed_out else "failed"
    identity = f"verified PID: {pid}" if pid is not None else "verified PID: unavailable"
    return DailyFailure(f"Daily AX {outcome} at {stage} ({identity}).")


FIXTURE_CHECK_FIELDS = DAILY_EVIDENCE_EXPECTED.keys() | {
    "webSocketUpgraded", "webSocketAuthenticated", "cancelledClientGetResponses", "logoutResponses",
}


def failure_with_fixture(failure, checks, *, driver_completed, drain_failed=False, failed_checks=None):
    observation = {name: value for name, value in checks.items()
                   if name in FIXTURE_CHECK_FIELDS and type(value) in (bool, int)}
    observation["driverObservationComplete"] = driver_completed
    if failed_checks is not None:
        observation["failedChecks"] = [name for name in DAILY_EVIDENCE_EXPECTED if name in failed_checks]
    encoded = json.dumps(observation, sort_keys=True, separators=(",", ":"))
    cleanup = " Cleanup failed at runner_server_drain." if drain_failed else ""
    return DailyFailure(f"{failure}{cleanup} Fixture checks: {encoded}.")


@contextmanager
def failure_phase(stage, pid=None):
    try:
        yield
    except DailyFailure:
        raise
    except (RunFailed, OSError, ValueError, RuntimeError, subprocess.SubprocessError):
        raise diagnostic_failure(stage, pid) from None


def run_driver(command, env, *, stages=DAILY_DRIVER_STAGES):
    try:
        result = subprocess.run(command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, timeout=180, check=False)
    except subprocess.TimeoutExpired as error:
        raise diagnostic_failure(*driver_diagnostics(error.stderr, stages), timed_out=True) from None
    except (OSError, ValueError, subprocess.SubprocessError):
        raise diagnostic_failure("runner_driver_launch") from None
    stage, pid = driver_diagnostics(result.stderr, stages)
    if result.returncode:
        raise diagnostic_failure(stage, pid)
    return result.stdout, pid


def validate_receipt(proof, executable_sha):
    fields = {
        "scenario": "daily-ax-only", "executableSHA256": executable_sha,
        "returnInsertedLineBreakWithoutPosting": True, "channelPosts": 1,
        "peerRepliesAtExactRoot": 1, "replyVisibleInThread": True, "signedOut": True,
    }
    if (not isinstance(proof, dict) or type(proof.get("pid")) is not int or proof["pid"] <= 0
            or any(type(proof.get(key)) is not type(value) or proof[key] != value for key, value in fields.items())):
        raise RunFailed("The driver returned no matching AX receipt.")
    return dict(fields, pid=proof["pid"])


def run(args):
    hosted = {"GITHUB_ACTIONS": "true", "RUNNER_ENVIRONMENT": "github-hosted",
              "RUNNER_OS": "macOS", "RUNNER_ARCH": "ARM64"}
    with failure_phase("runner_preflight"):
        if any(os.environ.get(key) != value for key, value in hosted.items()):
            raise RunFailed("Use the disposable GitHub-hosted macOS ARM64 job.")
        for digest in (args.expected_executable_sha256, args.expected_driver_sha256):
            if not re.fullmatch(r"[a-f0-9]{64}", digest):
                raise RunFailed("Expected approved lowercase SHA-256 digests.")
        args.driver = args.driver.resolve(strict=True)
        app = args.app.resolve(strict=True)
        # The caller independently verifies the ZIP provenance on this fresh VM.
        preflight(args)
        verified_executable(app, args.expected_executable_sha256)
    with failure_phase("runner_fixture"), tempfile.TemporaryDirectory(prefix="postroom-daily-ax-") as directory:
        scenario = Path(directory) / "scenario.json"
        server = DailyServer()
        worker = Thread(target=server.serve_forever)
        try:
            worker.start()
        except RuntimeError:
            server.server_close()
            raise
        pid = None
        primary_failure = None
        try:
            with failure_phase("runner_fixture"):
                fixture = server.fixture
                scenario.write_text(json.dumps(fixture.scenario()), encoding="utf-8")
                env = console_environment(args) | hosted | {
                    "MM_TEST_URL": f"http://127.0.0.1:{server.server_port}/",
                    "MM_TEST_USER_A": fixture.author["username"],
                    "MM_TEST_PASSWORD_A": fixture.password,
                    "MM_TEST_TOKEN_A": fixture.token_a,
                    "MM_TEST_TOKEN_B": fixture.token_b,
                    "MM_TEST_DAILY_ARM_TOKEN": fixture.arm_token,
                    "MM_TEST_DAILY_EXECUTABLE_SHA256": args.expected_executable_sha256,
                }
            output, pid = run_driver([args.driver, app, scenario, "--daily-ax-only"], env)
            with failure_phase("runner_receipt", pid):
                proof = validate_receipt(json.loads(output), args.expected_executable_sha256)
        except DailyFailure as error:
            primary_failure = error
        finally:
            try:
                with failure_phase("runner_server_drain", pid):
                    server.shutdown()
                    worker.join()
                    server.drain()
            except DailyFailure as error:
                raise failure_with_fixture(primary_failure or error, server.fixture_checks(),
                                           driver_completed=primary_failure is None,
                                           drain_failed=primary_failure is not None) from None
        if primary_failure is not None:
            raise failure_with_fixture(primary_failure, server.fixture_checks(), driver_completed=False) from None
        with failure_phase("runner_server_evidence", pid):
            try:
                proof.update(server.evidence(), driverSHA256=args.expected_driver_sha256)
            except DailyEvidenceError as error:
                raise failure_with_fixture(diagnostic_failure("runner_server_evidence", pid), error.checks,
                                           driver_completed=True, failed_checks=error.failed_checks) from None
        with failure_phase("runner_summary", pid), args.summary.open("x", encoding="utf-8") as file:
            json.dump(proof, file, sort_keys=True)
            file.write("\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ("app", "driver", "summary", "confirmed-home"):
        parser.add_argument(f"--{option}", type=Path, required=True)
    for artifact in ("driver", "executable"):
        parser.add_argument(f"--expected-{artifact}-sha256", required=True)
    parser.add_argument("--confirmed-uid", type=int, required=True)
    parser.add_argument("--confirm-disposable-arm64-vm", action="store_true", required=True)
    args = parser.parse_args()
    os.umask(0o077)
    try:
        run(args)
    except RunFailed as error:
        parser.exit(1, f"{error}\n")
    except (OSError, ValueError, subprocess.SubprocessError):
        parser.exit(1, f"{diagnostic_failure('runner_unreported')}\n")


if __name__ == "__main__":
    main()
