"""Verify an ordinary Draft #10 ZIP handoff immediately before a native driver."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess

REPO = "ivaseeq/mattermost-mac"
BASE = "0155522036c71d22c6441c8a7ffc6d04cf2c6fde"
PR_BASE_REF = "OP/postroom-d01-arm64-draft"
HEAD_REF = "OP/postroom-runner-console-probe-pr"
F03_BEFORE = "5fe071849f74db15e7117b3288f5ec02408305cc"
PINS = Path(__file__).with_name("package-pins.json")
SHA = re.compile(r"[a-f0-9]{40}")
ARCHIVE = re.compile(r"Postroom-[0-9][A-Za-z0-9.+-]*-macos-arm64\.zip")


class Rejected(ValueError):
    pass


def require(ok, category):
    if not ok:
        raise Rejected(category)


def verify_event(event, env, expected_before):
    pr = event["pull_request"]
    require(not any(key in env for key in ("DRAFT_EXIT_DIAGNOSTIC", "POSTROOM_QUIT_TIMELINE_FILE")),
            "diagnostic_environment")
    require((env.get("GITHUB_ACTIONS"), env.get("RUNNER_ENVIRONMENT"), env.get("RUNNER_OS"),
             env.get("RUNNER_ARCH")) == ("true", "github-hosted", "macOS", "ARM64"), "runner")
    require((env.get("GITHUB_REPOSITORY"), env.get("GITHUB_EVENT_NAME"), env.get("GITHUB_RUN_ATTEMPT"))
            == (REPO, "pull_request", "1")
            and (event["action"], event["number"], pr["state"]) == ("synchronize", 10, "open")
            and type(event["number"]) is int and pr["draft"] is True, "event")
    require((pr["base"]["sha"], pr["base"]["ref"], pr["base"]["repo"]["full_name"])
            == (BASE, PR_BASE_REF, REPO)
            and (pr["head"]["ref"], pr["head"]["repo"]["full_name"]) == (HEAD_REF, REPO), "refs")
    before, after = event["before"], event["after"]
    require(SHA.fullmatch(expected_before) and before == expected_before and SHA.fullmatch(after)
            and after != before and after == pr["head"]["sha"], "transition")
    return after


def verify_checkout(env, after):
    git = ["git", "-C", env["GITHUB_WORKSPACE"]]
    head = subprocess.check_output([*git, "rev-parse", "HEAD"], text=True).strip()
    require(SHA.fullmatch(head) and head == env["GITHUB_SHA"], "checkout")
    # Read the object header directly. The default shallow checkout may not
    # have either parent object even though the merge commit names both.
    raw = subprocess.check_output([*git, "cat-file", "commit", head])
    header = raw.split(b"\n\n", 1)[0].splitlines()
    parents = [line.removeprefix(b"parent ").decode("ascii") for line in header if line.startswith(b"parent ")]
    require(parents == [BASE, after], "checkout")


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def verify_files(root, pins):
    require(stat.S_ISDIR(root.lstat().st_mode), "scratch")
    for name in ("source", "bundle", "target", "generated-harness"):
        require(not os.path.lexists(root / name), "diagnostic_files")

    def ordinary_file(path, expected, category):
        require(stat.S_ISREG(path.lstat().st_mode) and digest(path) == expected, category)

    ordinary_file(root / "artifact.zip", pins["ARTIFACT_SHA256"], "outer_zip")
    archives = [path for path in root.iterdir() if ARCHIVE.fullmatch(path.name)]
    require(len(archives) == 1, "inner_zip")
    ordinary_file(archives[0], pins["ZIP_SHA256"], "inner_zip")
    bundle = root / "Postroom.app"
    for directory in (bundle, bundle / "Contents", bundle / "Contents/MacOS"):
        require(stat.S_ISDIR(directory.lstat().st_mode), "bundle")
    ordinary_file(bundle / "Contents/MacOS/postroom", pins["EXECUTABLE_SHA256"], "executable")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scenario", choices=("F03.outbox", "F08.save", "thread-attachment", "command-quit-401"))
    parser.add_argument("expected_before", help="Full approved predecessor pinned in this job.")
    args = parser.parse_args()
    try:
        # Keep the F03 predecessor exact. F08 requires the approved F03 head.
        require(args.expected_before == F03_BEFORE if args.scenario == "F03.outbox"
                else args.expected_before != F03_BEFORE, "scenario_predecessor")
        event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_bytes())
        after = verify_event(event, os.environ, args.expected_before)
        verify_checkout(os.environ, after)
        pins = json.loads(PINS.read_bytes())
        require(all(os.environ.get("PACKAGE_" + key) == str(value) for key, value in pins.items()), "pins")
        verify_files(Path(os.environ["RUNNER_TEMP"]).resolve(strict=True) / "postroom-draft-exit", pins)
    except Rejected as error:
        parser.exit(1, f"Ordinary ZIP guard rejected {error}.\n")
    except (OSError, KeyError, TypeError, ValueError, subprocess.SubprocessError):
        parser.exit(1, "Ordinary ZIP guard rejected missing or invalid evidence.\n")
    print("Ordinary ZIP and executable verified.")


if __name__ == "__main__":
    main()
