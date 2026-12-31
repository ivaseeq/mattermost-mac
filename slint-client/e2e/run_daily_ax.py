"""Run one native AX send/reply smoke on an already approved hosted ARM64 VM."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
from threading import Thread

from daily_ax_fixture import DailyServer
from run_draft_exit import RunFailed, console_environment, preflight, verified_executable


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
    with tempfile.TemporaryDirectory(prefix="postroom-daily-ax-") as directory:
        scenario = Path(directory) / "scenario.json"
        server = DailyServer()
        worker = Thread(target=server.serve_forever)
        worker.start()
        try:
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
            result = subprocess.run([args.driver, app, scenario, "--daily-ax-only"], env=env,
                                    stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                    stderr=subprocess.DEVNULL, timeout=180, check=True)
            proof = validate_receipt(json.loads(result.stdout), args.expected_executable_sha256)
        finally:
            server.shutdown()
            worker.join()
            server.drain()
        proof.update(server.evidence(), driverSHA256=args.expected_driver_sha256)
        with args.summary.open("x", encoding="utf-8") as file:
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
        parser.exit(1, "Could not complete the daily AX smoke or its independent server checks.\n")


if __name__ == "__main__":
    main()
