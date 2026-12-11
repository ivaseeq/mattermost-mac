#!/usr/bin/env python3
"""Load 100 channels and 50,000 text posts into an existing disposable fixture."""
import argparse
import json
import os
from pathlib import Path
import re
import tempfile
import time
import zipfile

from fixture import api, compose


def records():
    yield {"type": "version", "version": 1}
    for room in range(100):
        yield {"type": "channel", "channel": {
            "team": "native-client", "name": f"profile-{room:03}",
            "display_name": f"Profile {room:03}", "type": "O"}}
    for room in range(100):
        for row in range(500):
            body = f"Profile {room:03} · update {row:03}. Reviewed the latest changes."
            if row % 5 == 0:
                body += "\n\n```swift\nlet message = channel.history.last\n```"
            yield {"type": "post", "post": {
                "team": "native-client", "channel": f"profile-{room:03}",
                "user": "linden" if row % 2 == 0 else "river", "message": body,
                "create_at": 1750000000000 + 1000 * row + room}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("project", help="suffix passed to fixture.py")
    args = parser.parse_args()
    if not re.fullmatch("[a-z0-9][a-z0-9-]{0,30}", args.project):
        parser.error("invalid fixture identifier")
    project = "mmac-test-" + args.project
    base = os.environ["MM_TEST_URL"]
    endpoint = compose(project, "unused", "port", "chat", "8065", capture=True).strip()
    if base != "http://" + endpoint or not re.fullmatch(r"127\.0\.0\.1:\d+", endpoint):
        parser.error("the environment must belong to this local Compose fixture")
    token = os.environ["MM_TEST_TOKEN_A"]
    user, _ = api(base, "users/me", token=token)
    team, _ = api(base, "teams/name/native-client", token=token)
    if user["username"] != "linden" or team["id"] != os.environ["MM_TEST_TEAM"]:
        parser.error("expected the generated test workspace")
    # Fixed timestamps and identifiers make repeated imports idempotent.
    with tempfile.TemporaryDirectory() as directory:
        archive = Path(directory) / "profile.zip"
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as bundle:
            with bundle.open("mattermost_import.jsonl", "w") as stream:
                for item in records():
                    stream.write((json.dumps(item) + "\n").encode())
        archive.chmod(0o644)  # The archive contains only generated messages.
        compose(project, "unused", "cp", str(archive), "chat:/tmp/profile.zip")
    def mmctl(*args):
        return compose(project, "unused", "exec", "-T", "chat", "mmctl", "--local",
                       "--json", *args, capture=True)
    result = json.loads(mmctl("import", "process", "--bypass-upload", "--workers", "4",
                              "/tmp/profile.zip"))
    job = result[0] if isinstance(result, list) else result
    job_id = job if isinstance(job, str) else job["id"]
    for _ in range(300):
        current, _ = api(base, f"jobs/{job_id}", token=token)
        if current["status"] == "success":
            break
        if current["status"] in ("error", "canceled", "warning"):
            raise RuntimeError(f"Bulk import finished with {current['status']}: {current.get('data')}")
        time.sleep(2)
    else:
        raise TimeoutError("Bulk import timed out")
    for room in range(100):
        channel, _ = api(base, f"teams/{team['id']}/channels/name/profile-{room:03}", token=token)
        api(base, f"channels/{channel['id']}/members", {"user_id": user["id"]}, token)
    print("Profile ready: 100 channels, 500 posts per channel.")


if __name__ == "__main__":
    main()
