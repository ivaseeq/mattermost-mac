"""Run the Postroom HTTPS startup probe in two isolated child processes."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import ssl
import subprocess
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Event, Thread


def certificates(root):
    def openssl(*args):
        result = subprocess.run(
            ["openssl", *args], cwd=root, text=True, capture_output=True, timeout=15
        )
        if result.returncode:
            raise RuntimeError(f"could not generate the TLS fixture\n{result.stderr}")

    (root / "cert.cnf").write_text(
        "[req]\ndistinguished_name = dn\n[dn]\n"
        "[ca]\nbasicConstraints = critical,CA:TRUE\nkeyUsage = critical,keyCertSign\n"
        "subjectKeyIdentifier = hash\n"
        "[server]\nbasicConstraints = critical,CA:FALSE\n"
        "authorityKeyIdentifier = keyid:always\n"
        "subjectAltName = DNS:localhost,IP:127.0.0.1\nextendedKeyUsage = serverAuth\n"
    )
    for ca in ("trusted", "unrelated"):
        openssl(
            "req", "-new", "-x509", "-newkey", "rsa:2048", "-nodes", "-sha256",
            "-subj", f"/CN=Postroom {ca} test CA", "-days", "1", "-config", "cert.cnf",
            "-extensions", "ca", "-keyout", f"{ca}.key", "-out", f"{ca}.pem",
        )
    openssl(
        "req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
        "-config", "cert.cnf", "-keyout", "server.key", "-out", "server.csr",
    )
    openssl(
        "x509", "-req", "-in", "server.csr", "-CA", "trusted.pem", "-CAkey", "trusted.key",
        "-set_serial", "1", "-days", "1", "-sha256", "-extfile", "cert.cnf",
        "-extensions", "server", "-out", "server.pem",
    )


def run(test_binary, mode="dispatch"):
    requests = []
    b_signed_in = Event()
    two_installation_probes = {
        "two-installations": "ordinary_https_add_and_switch_isolate_identical_ids",
        "ordinary-mfa-cancel": "ordinary_https_mfa_cancel_preserves_source_draft",
        "ordinary-login-error": "ordinary_https_add_login_error_preserves_source_draft",
    }
    distinct_installations = mode in two_installation_probes

    class Fixture(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            authorization = self.headers.get_all("Authorization", [])
            installation = self.server.fixture_account
            if authorization == ["Bearer fixture-a"] and installation in (None, "a"):
                account = "a"
            elif (authorization == ["Bearer fixture-b"] and b_signed_in.is_set()
                  and installation in (None, "b")):
                account = "b"
            else:
                requests.append(("unexpected-authorization", None))
                self.send_error(401)
                return
            dispatch = mode != "dispatch" or len(requests) >= len(trusted_requests)
            if account and self.path == "/mattermost/api/v4/users/me":
                requests.append(("me", account))
                self.reply(identities[account])
            elif account and self.path == "/mattermost/api/v4/users/me/teams":
                requests.append(("teams", account))
                team = "shared-team" if dispatch else f"team-{account}"
                self.reply([{"id": team, "name": team, "display_name": ""}])
            elif account and dispatch and self.dispatch_read(account):
                return
            else:
                requests.append(("unexpected-get", None))
                self.send_error(404)

        def dispatch_read(self, account):
            user = identities[account]["id"]
            member = {"channel_id": "shared-room", "user_id": user, "roles": "channel_user"}
            channel = {"id": "shared-room", "team_id": "shared-team", "type": "O",
                       "name": "shared", "display_name": "Shared", "delete_at": 0}
            routes = {
                "users/me/channels": [channel],
                "users/me/teams/shared-team/channels/members": [member],
                "users/me/preferences": [],
                "channels/shared-room": channel,
                "channels/shared-room/posts": {"order": [], "posts": {}},
                f"channels/shared-room/members/{user}": member,
                f"teams/shared-team/members/{user}": {
                    "team_id": "shared-team", "user_id": user, "roles": "team_user", "delete_at": 0,
                },
                f"users/{user}/teams/shared-team/channels/categories": {"order": [], "categories": []},
            }
            path = self.path.split("?", 1)[0].removeprefix("/mattermost/api/v4/")
            if path == "websocket":
                self.send_error(503)
                return True
            if path not in routes:
                return False
            requests.append((path, account))
            self.reply(routes[path])
            return True

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            if (self.server.fixture_account in (None, "b")
                    and self.path == "/mattermost/api/v4/users/login"
                    and not self.headers.get_all("Authorization")
                    and not self.headers.get_all("Cookie") and 0 < length <= 4096
                    and json.loads(self.rfile.read(length)) == {
                        "login_id": "alice" if distinct_installations else "bob",
                        "password": "fixture-password-b",
                    }):
                requests.append(("login", "b"))
                if mode in ("mfa-cancel", "ordinary-mfa-cancel"):
                    self.reply({"id": "mfa.validate_token.authenticate.app_error"}, status=401)
                elif mode == "ordinary-login-error":
                    self.reply({"id": "api.user.login.invalid_credentials.app_error"}, status=401)
                else:
                    b_signed_in.set()
                    self.reply(identities["b"], token="fixture-b")
            else:
                requests.append(("unexpected-post", None))
                self.send_error(404)

        def reply(self, payload, token=None, status=200):
            data = json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            if token:
                self.send_header("Token", token)
            self.end_headers()
            self.wfile.write(data)

    identities = {"a": {"id": "a", "username": "alice"}, "b": {"id": "b", "username": "bob"}}
    if distinct_installations:
        identities = dict.fromkeys(("a", "b"), {"id": "shared-user", "username": "alice"})
    trusted_requests = [
        ("me", "a"), ("teams", "a"), ("login", "b"), ("me", "b"),
        ("teams", "b"), ("me", "b"), ("me", "a"), ("teams", "a"),
    ]
    with tempfile.TemporaryDirectory(prefix="postroom-https-") as temp:
        root = Path(temp)
        certificates(root)
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(root / "server.pem", root / "server.key")
        with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server, ExitStack() as peers:
            server.fixture_account = "a" if distinct_installations else None
            server.socket = tls.wrap_socket(server.socket, server_side=True)
            thread = Thread(target=server.serve_forever)
            thread.start()
            try:
                env = os.environ.copy()
                env.pop("SSL_CERT_DIR", None)
                host = "127.0.0.1" if mode != "dispatch" else "localhost"
                env["POSTROOM_TEST_HTTPS_INSTALLATION"] = f"https://{host}:{server.server_port}/mattermost"
                if distinct_installations:
                    peer = peers.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Fixture))
                    peer.fixture_account = "b"
                    peer.socket = tls.wrap_socket(peer.socket, server_side=True)
                    worker = Thread(target=peer.serve_forever)
                    worker.start()
                    peers.callback(worker.join)
                    peers.callback(peer.shutdown)
                    env["POSTROOM_TEST_HTTPS_SECOND_INSTALLATION"] = f"https://127.0.0.1:{peer.server_port}/mattermost"
                    env["SSL_CERT_FILE"] = str(root / "trusted.pem")
                    env["POSTROOM_TEST_TLS_TRUST"] = "trusted"
                    probe(test_binary, env, f"startup_handoff::{two_installation_probes[mode]}")
                    if any(kind.startswith("unexpected-") for kind, _ in requests):
                        raise RuntimeError("request crossed HTTPS installations or used an unexpected route")
                    logins = [i for i, request in enumerate(requests) if request == ("login", "b")]
                    if len(logins) != 1 or ("me", "a") not in requests[:logins[0]]:
                        raise RuntimeError("A must resume before the single login on B")
                    before, after = requests[:logins[0]], requests[logins[0] + 1:]
                    if any(account == "b" for _, account in before):
                        raise RuntimeError("B received a request before its login")
                    if mode == "two-installations":
                        if not {("me", "b"), ("channels/shared-room/posts", "b"), ("me", "a")} <= set(after):
                            raise RuntimeError("missing account-scoped reads after adding B")
                    elif any(account == "b" for _, account in after) or b_signed_in.is_set():
                        raise RuntimeError("B must not obtain a session, read a channel or receive a post")
                    return
                if mode == "mfa-cancel":
                    env["SSL_CERT_FILE"] = str(root / "trusted.pem")
                    env["POSTROOM_TEST_TLS_TRUST"] = "trusted"
                    probe(test_binary, env, "mfa_cancel::https_mfa_cancel_persists_an_edit_accepted_before_add")
                    if requests.count(("login", "b")) != 1 or ("me", "b") in requests:
                        raise RuntimeError("MFA Cancel must leave B unverified")
                    if any(kind.startswith("unexpected-") for kind, _ in requests):
                        raise RuntimeError("unexpected MFA Cancel REST request")
                    return
                if mode == "startup-handoff":
                    env["SSL_CERT_FILE"] = str(root / "trusted.pem")
                    env["POSTROOM_TEST_TLS_TRUST"] = "trusted"
                    probe(test_binary, env, "startup_handoff::ordinary_numeric_https_resume_transfers_to_add")
                    if requests.count(("me", "a")) < 2:
                        raise RuntimeError("Resume and managed Add must each verify A")
                    if any(account != "a" or kind == "login" for kind, account in requests):
                        raise RuntimeError("ordinary handoff must leave only A authenticated")
                    return
                if mode == "add":
                    env["SSL_CERT_FILE"] = str(root / "trusted.pem")
                    env["POSTROOM_TEST_TLS_TRUST"] = "trusted"
                    probe(test_binary, env, "add_callbacks::https_add_then_switch_back_through_account_callbacks")
                    logins = [i for i, (kind, _) in enumerate(requests) if kind == "login"]
                    if len(logins) != 1 or ("me", "a") not in requests[:logins[0]]:
                        raise RuntimeError("Add must authenticate B once after verifying A")
                    if ("me", "b") in requests[:logins[0]] or ("me", "b") not in requests[logins[0]:]:
                        raise RuntimeError("B must become available through the Add login")
                    if ("me", "a") not in requests[logins[0]:]:
                        raise RuntimeError("A was not reverified after Add")
                    if any(kind.startswith("unexpected-") for kind, _ in requests):
                        raise RuntimeError("unexpected Add or Switch REST request")
                    return
                for case, ca, expected in (
                    ("untrusted", "unrelated.pem", []),
                    ("trusted", "trusted.pem", trusted_requests),
                ):
                    env["SSL_CERT_FILE"] = str(root / ca)
                    env["POSTROOM_TEST_TLS_TRUST"] = case
                    probe(test_binary, env, "https_transport_and_dispatch_preserve_two_drafts_on_one_installation")
                    if requests[:len(expected)] != expected or (case == "untrusted" and requests):
                        raise RuntimeError(f"unexpected REST requests during {case} probe")
                    if case == "trusted":
                        dispatched = requests[len(expected):]
                        if any(kind.startswith("unexpected-") for kind, _ in dispatched):
                            raise RuntimeError("unexpected dispatcher REST route or authorization")
                        if [account for kind, account in dispatched if kind == "me"] != ["a", "b", "a"]:
                            raise RuntimeError("dispatcher did not verify A, B and A in order")
                        if not {("users/me/channels", "a"), ("users/me/channels", "b")} <= set(dispatched):
                            raise RuntimeError("missing account-scoped dispatcher directory reads")
                    print(f"{case}: passed")
            finally:
                server.shutdown()
                thread.join()


def probe(test_binary, env, name):
    result = subprocess.run(
        [str(test_binary), "--exact", "--ignored", f"controller::send_tests::https_accounts::{name}"],
        env=env, text=True, capture_output=True, timeout=40,
    )
    if result.returncode or "1 passed" not in result.stdout:
        raise RuntimeError(f"{name} probe failed\n{result.stdout}{result.stderr}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test_binary", type=Path)
    parser.add_argument("--mode", default="dispatch", choices=(
        "dispatch", "add", "mfa-cancel", "startup-handoff", "two-installations",
        "ordinary-mfa-cancel", "ordinary-login-error",
    ))
    args = parser.parse_args()
    run(args.test_binary.resolve(strict=True), args.mode)
