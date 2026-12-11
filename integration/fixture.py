#!/usr/bin/env python3
"""Manage a disposable Mattermost instance for client integration tests."""
import argparse
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import subprocess
import time
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen


def compose(project, password, *args, capture=False):
    command = ["docker", "compose", "--file", str(Path(__file__).with_name("compose.yaml")),
               "--project-name", project, *args]
    return subprocess.run(command, env={**os.environ, "MM_FIXTURE_DB_PASSWORD": password},
                          text=True, capture_output=capture, check=True).stdout


def api(base, path, data=None, token=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = f"Bearer {token}"
    body = json.dumps(data).encode() if data is not None else None
    request = Request(f"{base}/api/v4/{path}", data=body, headers=headers)
    with urlopen(request, timeout=10) as response:
        return json.load(response), response.headers


def provision(project, output):
    password = secrets.token_hex(24)
    compose(project, password, "up", "-d")
    endpoint = compose(project, password, "port", "chat", "8065", capture=True).strip()
    if not re.fullmatch(r"127\.0\.0\.1:\d+", endpoint):
        raise ValueError("Expected a loopback-only test endpoint")
    forwarded_port = os.environ.get("MM_TEST_FORWARDED_PORT")
    if forwarded_port:
        port = int(forwarded_port)
        if not 1 <= port <= 65535:
            raise ValueError("Invalid forwarded port")
        endpoint = f"127.0.0.1:{port}"
    base = f"http://{endpoint}"
    for _ in range(420):
        try:
            if api(base, "system/ping")[0]["status"] == "OK":
                break
        except (URLError, TimeoutError, ConnectionError):
            pass
        time.sleep(1)
    else:
        compose(project, password, "ps", "-a")
        raise RuntimeError("Test server did not start")

    # Use the local administration socket to bootstrap an isolated workspace.
    def mmctl(*args):
        compose(project, password, "exec", "-T", "chat", "mmctl", "--local", *args,
                capture=True)

    accounts = []
    for username in ("linden", "river"):
        secret = secrets.token_urlsafe(24) + "a9!A"
        mmctl("user", "create", "--email", f"{username}@example.test",
              "--username", username, "--password", secret)
        user, headers = api(base, "users/login", {"login_id": username, "password": secret})
        accounts.append((username, secret, user["id"], headers["Token"]))
    mmctl("team", "create", "--name", "native-client", "--display-name", "Native Client")
    mmctl("team", "users", "add", "native-client", "linden", "river")
    team, _ = api(base, "teams/name/native-client", token=accounts[0][3])
    channel, _ = api(base, f"teams/{team['id']}/channels/name/town-square", token=accounts[0][3])
    values = {"MM_TEST_URL": base, "MM_TEST_CHANNEL": channel["id"],
              "MM_TEST_TEAM": team["id"], "MM_TEST_OAUTH": "1"}
    for label, (username, secret, user_id, token) in zip("AB", accounts):
        values.update({f"MM_TEST_USER_{label}": username, f"MM_TEST_PASSWORD_{label}": secret,
                       f"MM_TEST_USER_ID_{label}": user_id, f"MM_TEST_TOKEN_{label}": token})
    with output.open("x") as stream:
        for key, value in values.items():
            stream.write(f"export {key}={shlex.quote(value)}\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["up", "down"])
    parser.add_argument("project", help="unique lowercase suffix for this disposable instance")
    parser.add_argument("environment", type=Path, help="new, private environment file")
    args = parser.parse_args()
    if not re.fullmatch("[a-z0-9][a-z0-9-]{0,30}", args.project):
        parser.error("use a short lowercase project identifier")
    os.umask(0o077)
    project = "mmac-test-" + args.project
    def teardown():
        compose(project, "unused", "down", "--volumes", "--remove-orphans")
    if args.action == "down":
        teardown()
        args.environment.unlink(missing_ok=True)
        return
    if args.environment.exists() or compose(project, "unused", "ps", "-aq", capture=True).strip():
        parser.error("this fixture already exists")
    try:
        provision(project, args.environment)
    except Exception as error:
        teardown()
        args.environment.unlink(missing_ok=True)
        # A raw exception from mmctl may contain generated credentials in its argv.
        raise SystemExit(f"Fixture setup failed ({type(error).__name__})") from None
    print(f"Fixture ready; credentials written to {args.environment}")


if __name__ == "__main__":
    main()
