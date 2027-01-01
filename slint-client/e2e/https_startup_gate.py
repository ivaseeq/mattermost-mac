"""Run the Postroom HTTPS startup probe in two isolated child processes."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
import errno
import json
import os
from pathlib import Path
from select import select
import socket
import ssl
import sys
import subprocess
import tempfile
from http.client import HTTPSConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Event, Lock, Thread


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


DNS_A = "postroom-a.localhost"
DNS_B = "postroom-b.localhost"


def named_tls_contexts(root):
    def issue(name, host, ca):
        ext = root / f"{name}.cnf"
        ext.write_text(
            "basicConstraints=critical,CA:FALSE\nauthorityKeyIdentifier=keyid:always\n"
            f"subjectAltName=DNS:{host}\nextendedKeyUsage=serverAuth\n"
        )
        commands = (
            ["req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", f"/CN={host}",
             "-keyout", f"{name}.key", "-out", f"{name}.csr"],
            ["x509", "-req", "-in", f"{name}.csr", "-CA", f"{ca}.pem", "-CAkey", f"{ca}.key",
             "-set_serial", {"dns-a": "2", "dns-b": "3", "dns-untrusted": "4"}[name], "-days", "1",
             "-sha256", "-extfile", ext.name, "-out", f"{name}.pem"],
        )
        for command in commands:
            subprocess.run(["openssl", *command], cwd=root, check=True, capture_output=True, timeout=15)
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(root / f"{name}.pem", root / f"{name}.key")
        return tls

    a = issue("dns-a", DNS_A, "trusted")
    b = issue("dns-b", DNS_B, "trusted")
    # The SAN-negative listener uses A's valid certificate, but needs
    # a separate context so its SNI observation cannot affect A.
    wrong_san = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    wrong_san.load_cert_chain(root / "dns-a.pem", root / "dns-a.key")
    return a, {"trusted": b, "bad-san": wrong_san, "bad-ca": issue("dns-untrusted", DNS_B, "unrelated")}


def drain_listener(server):
    # The client has exited and the serving loop stopped. Consume work
    # already queued by the OS, then close and join all accepted handlers.
    server.socket.setblocking(False)
    try:
        while True:
            try:
                request, address = server.get_request()
            except BlockingIOError:
                break
            server.process_request(request, address)
    finally:
        server.server_close()


def connect_error_class(error):
    for kind, label in (
        (ConnectionResetError, "connection_reset"),
        (BrokenPipeError, "broken_pipe"),
        (TimeoutError, "timeout"),
        (ValueError, "value_error"),
    ):
        if isinstance(error, kind):
            return label
    if isinstance(error, OSError):
        return {
            errno.ENOTCONN: "not_connected",
            errno.EBADF: "bad_descriptor",
            errno.EINVAL: "invalid_argument",
            errno.ECONNABORTED: "connection_aborted",
        }.get(error.errno, "other_os_error")
    return "other_error"


class ConnectProgress:
    ORDER = ("received", "upstream_connected", "established", "finished")

    def __init__(self):
        self.routes = {"A": set(), "B": set()}
        self.accepted = 0
        self.finished = 0
        self.refusals = set()
        self.handler_errors = set()
        self.http_peers = {}
        self.last_http = ("unobserved", "unobserved")
        self.phase = "fixture_setup"
        self.child = "not_started"
        self.proxy_drain = "not_started"
        self.tls_drain = "not_started"
        self.lock = Lock()

    def mark(self, slot, stage):
        with self.lock:
            self.routes[slot].add(stage)

    def count(self, field):
        with self.lock:
            setattr(self, field, getattr(self, field) + 1)

    def refuse(self, reason):
        with self.lock:
            self.refusals.add(reason)

    def track_http_peer(self, port):
        with self.lock:
            self.http_peers[port] = ("unobserved", "unobserved")

    def forget_http_peer(self, port):
        with self.lock:
            return self.http_peers.pop(port, None)

    def observe_http(self, port, endpoint, stage):
        with self.lock:
            if port in self.http_peers:
                self.last_http = self.http_peers[port] = (endpoint, stage)

    def handler_error(self, slot, kind, site, direction, eof, phase, http_peer=None, last_http=None):
        with self.lock:
            exchange = self.http_peers.get(http_peer, last_http)
            fields = (slot, kind, site, direction, eof, phase)
            if exchange is not None:
                fields += ("last_http", *exchange)
            self.handler_errors.add(fields)

    def single_failure(self, env):
        with self.lock:
            route = "mismatch"
            if "wrong_authority" not in self.refusals:
                if "upstream_connected" in self.routes["A"]:
                    route = "exact"
                elif "received" in self.routes["A"]:
                    route = "unestablished"
                elif self.proxy_drain == "not_started":
                    route = "unobserved"
            relay = "failed" if self.handler_errors else "no_error_observed"
            endpoint, stage = self.last_http
        return (
            f"DNS HTTPS CONNECT: case=same-installation phase={self.phase} "
            f"child={self.child} route={route} relay={relay} "
            f"last_http={endpoint}/{stage} tls_drain={self.tls_drain} "
            + self.format(request_method_present="REQUEST_METHOD" in env,
                          drained=self.proxy_drain == "complete", drain_state=self.proxy_drain)
        )

    def format(self, *, request_method_present, drained, drain_state=None):
        with self.lock:
            stages = [
                f"{slot}={next((step for step in reversed(self.ORDER) if step in self.routes[slot]), 'missing')}"
                for slot in ("A", "B")
            ]
            return " ".join([
                *stages, f"accepted={self.accepted}", f"finished={self.finished}",
                f"refused={','.join(sorted(self.refusals)) or 'none'}",
                f"drain={drain_state or ('complete' if drained else 'failed')}",
                f"request_method_present={'yes' if request_method_present else 'no'}",
                *("handler=" + "/".join(error) for error in sorted(self.handler_errors)),
            ])


@contextmanager
def named_https_proxy(a_port, b_port=None, progress=None):
    """Route only the configured literal CONNECT authorities to the fixture sockets."""
    routes = {f"{DNS_A}:{a_port}": ("A", a_port)}
    if b_port is not None:
        routes[f"{DNS_B}:{b_port}"] = ("B", b_port)
    progress = progress if progress is not None else ConnectProgress()
    attempted = set()
    refused = Event()
    draining = Event()

    class ConnectOnly(BaseHTTPRequestHandler):
        rbufsize = 0

        def __init__(self, *args):
            self.route_slot = "none"
            self.step = ("setup", "client")
            self.eof = set()
            self.http_peer = None
            self.last_http = None
            try:
                super().__init__(*args)
            except Exception as error:
                self.record_failure(connect_error_class(error))
                raise

        def record_failure(self, kind):
            eof = "both" if len(self.eof) == 2 else next(iter(self.eof), "none")
            progress.handler_error(
                self.route_slot, kind, *self.step, eof,
                "draining" if draining.is_set() else "serving",
                self.http_peer, self.last_http,
            )

        def stop_tracking_http(self):
            self.last_http = progress.forget_http_peer(self.http_peer)
            self.http_peer = None

        def log_message(self, *_):
            pass

        def send_error(self, *args, **kwargs):
            refused.set()
            progress.refuse("http_rejected")
            super().send_error(*args, **kwargs)

        def setup(self):
            self.request.settimeout(5)
            super().setup()
            self.step = ("request", "client")

        def finish(self):
            previous = self.step
            self.step = ("finish", "client")
            super().finish()
            self.step = previous

        def do_CONNECT(self):
            route = routes.get(self.path)
            if route is None:
                progress.refuse("wrong_authority")
            else:
                self.route_slot = route[0]
                progress.mark(self.route_slot, "received")
            if (route is None or self.headers.get_all("Transfer-Encoding")
                    or self.headers.get_all("Content-Length", []) not in ([], ["0"])
                    or self.headers.get_all("Authorization")
                    or self.headers.get_all("Proxy-Authorization")):
                self.send_error(403)
                return
            slot, port = route
            self.step = ("upstream_connect", "upstream")
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as peer, ExitStack() as tracking:
                peer.settimeout(5)
                peer.connect(("127.0.0.1", port))
                if b_port is None:
                    # Correlate only with fixture HTTP on this exact tunnel.
                    # A direct WebSocket cannot be assigned to a CONNECT.
                    self.http_peer = peer.getsockname()[1]
                    progress.track_http_peer(self.http_peer)
                    tracking.callback(self.stop_tracking_http)
                progress.mark(slot, "upstream_connected")
                attempted.add(self.path)
                streams = {self.connection: peer, peer: self.connection}
                try:
                    self.step = ("connect_response", "client")
                    self.send_response_only(200, "Connection Established")
                    self.end_headers()
                    progress.mark(slot, "established")
                    while streams:
                        self.step = ("relay_select", "none")
                        readable, _, _ = select(list(streams), [], [], 5)
                        if not readable:
                            refused.set()
                            progress.refuse("relay_failed")
                            self.record_failure("no_readiness")
                            return
                        for source in readable:
                            origin = "client" if source is self.connection else "upstream"
                            direction = "client_to_upstream" if source is self.connection else "upstream_to_client"
                            self.step = ("relay_recv", direction)
                            data = source.recv(65536)
                            target = streams[source]
                            if data:
                                self.step = ("relay_send", direction)
                                target.sendall(data)
                            else:
                                self.eof.add(origin)
                                del streams[source]
                                self.step = ("relay_half_close", direction)
                                try:
                                    target.shutdown(socket.SHUT_WR)
                                except OSError as error:
                                    # Both reads reached EOF and all sends returned.
                                    if streams or error.errno != errno.ENOTCONN:
                                        raise
                except (ConnectionResetError, BrokenPipeError, TimeoutError) as error:
                    refused.set()
                    progress.refuse("relay_failed")
                    self.record_failure(connect_error_class(error))
                    # The TLS listener still requires the expected alert and SNI.
                    return
                progress.mark(slot, "finished")

    class Proxy(ThreadingHTTPServer):
        daemon_threads = False

        def process_request_thread(self, request, address):
            progress.count("accepted")
            try:
                super().process_request_thread(request, address)
            finally:
                progress.count("finished")

        def handle_error(self, *_):
            refused.set()
            progress.refuse("handler_error")

    with Proxy(("127.0.0.1", 0), ConnectOnly) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server.server_port, attempted, refused
        finally:
            draining.set()
            server.shutdown()
            thread.join()
            drain_listener(server)


class CertificateRefusal:
    ALERTS = {
        "bad-san": {"TLS_ALERT_BAD_CERTIFICATE", "SSLV3_ALERT_BAD_CERTIFICATE",
                    "SSLV3_ALERT_CERTIFICATE_UNKNOWN", "TLS_ALERT_CERTIFICATE_UNKNOWN"},
        "bad-ca": {"TLSV1_ALERT_UNKNOWN_CA", "TLS_ALERT_UNKNOWN_CA"},
    }

    def __init__(self, case):
        self.case = case
        self.handshakes = []

    @staticmethod
    def capture_sni(connection, name, _context):
        connection.postroom_test_sni = name

    def record(self, connection, reason):
        self.handshakes.append((getattr(connection, "postroom_test_sni", None), reason))

    def verify(self):
        if not self.handshakes:
            raise RuntimeError(f"No TLS handshake attempted on B in {self.case}")
        if any(name != DNS_B or reason not in self.ALERTS[self.case] for name, reason in self.handshakes):
            raise RuntimeError(f"B did not receive the expected certificate alert in {self.case}")


class DrainingServer(ThreadingHTTPServer):
    daemon_threads = False

    def __init__(self, handler, tls, account=None, refusal=None):
        self.tls = tls
        self.refusal = refusal
        if refusal is not None:
            self.tls.sni_callback = refusal.capture_sni
        self.fixture_account = account
        self.handler_errors = []
        super().__init__(("127.0.0.1", 0), handler)

    def process_request_thread(self, request, address):
        # Do not block accept on a peer that has not begun its TLS handshake.
        request.settimeout(5)
        connection = request
        try:
            connection = self.tls.wrap_socket(request, server_side=True, do_handshake_on_connect=False)
            connection.do_handshake()
        except (ssl.SSLError, ConnectionResetError, BrokenPipeError) as error:
            if self.refusal is not None:
                self.refusal.record(connection, getattr(error, "reason", None))
            connection.close()
            return
        except Exception:
            self.handle_error(connection, address)
            connection.close()
            return
        if self.refusal is not None:
            self.refusal.record(connection, None)
        super().process_request_thread(connection, address)

    def handle_error(self, request, address):
        error = sys.exc_info()[1]
        if not isinstance(error, (BrokenPipeError, ConnectionResetError)):
            self.handler_errors.append(error)

    def drain(self):
        drain_listener(self)
        if self.handler_errors:
            raise RuntimeError("HTTPS fixture handler failed during the probe") from self.handler_errors[0]


@contextmanager
def running_server(handler, tls, account=None, refusal=None):
    with DrainingServer(handler, tls, account, refusal) as server:
        thread = Thread(target=server.serve_forever)
        thread.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            thread.join()
            server.drain()


@contextmanager
def run_case_tls_servers(progress=None):
    failed = set()
    started = set()

    def close(slot, server):
        try:
            server.close()
        except Exception:
            failed.add(slot)

    def message():
        return "HTTPS fixture TLS drain failed: " + ",".join(sorted(failed))

    try:
        with ExitStack() as servers:
            def start(slot, handler, tls, account=None, refusal=None):
                server = ExitStack()
                port = server.enter_context(running_server(handler, tls, account, refusal))
                # Finish both TLS listeners regardless of any earlier cleanup error.
                servers.callback(close, slot, server)
                started.add(slot)
                return port

            yield start
    except BaseException as error:
        if failed:
            error.add_note(message())
        raise
    finally:
        if progress is not None and started:
            progress.tls_drain = "failed" if failed else "complete"
    if failed:
        raise RuntimeError(message())


def reject_unexpected_requests(requests):
    if any(kind.startswith("unexpected-") for kind, _ in requests):
        raise RuntimeError("unexpected HTTPS fixture request")


def verify_dns_reauth(journal, add_index):
    renewed = [i for i, entry in enumerate(journal) if entry == ("renew", "a")]
    boundary = renewed[0] if renewed else len(journal)
    expired_before = journal[add_index + 1:boundary].count(("expired", "a"))
    after = journal[boundary + 1:]
    app_reads = after.count(("renewed-protected-read", "a"))
    me_checks = after.count(("renewed-me", "a"))
    if len(renewed) != 1 or expired_before == 0 or app_reads == 0 or me_checks == 0:
        raise RuntimeError(
            "DNS HTTPS reauth evidence incomplete: "
            f"renew_count={len(renewed)} expired_before_renew={expired_before} "
            f"renewed_app_reads={app_reads} renewed_me_checks={me_checks}"
        )


def verify_child_connect_routes(attempted, refused, a_port, b_port):
    expected = {f"{DNS_A}:{a_port}"}
    if b_port is not None:
        expected.add(f"{DNS_B}:{b_port}")
    if refused.is_set() or attempted != expected:
        if b_port is None:
            raise RuntimeError("DNS HTTPS child did not use the single exact fixture CONNECT route")
        raise RuntimeError("DNS HTTPS child did not use both exact fixture CONNECT routes")


def probe_named_child(test_binary, env, name, a_port, b_port, case, progress=None):
    progress = progress if progress is not None else ConnectProgress()
    primary = None
    drained = False
    try:
        with named_https_proxy(a_port, b_port, progress) as (port, attempted, refused):
            progress.proxy_drain = "failed"
            try:
                child = dict(env, HTTPS_PROXY=f"http://127.0.0.1:{port}")
                progress.child = "failed"
                probe(test_binary, child, name)
                progress.child = "passed"
            except (RuntimeError, OSError, subprocess.SubprocessError) as error:
                primary = error
        drained = True
        progress.proxy_drain = "complete"
        if primary is not None:
            raise primary
        verify_child_connect_routes(attempted, refused, a_port, b_port)
    except (RuntimeError, OSError, subprocess.SubprocessError) as error:
        failure = primary or error
        failure.add_note(f"DNS HTTPS CONNECT: case={case} " + progress.format(
            request_method_present="REQUEST_METHOD" in env, drained=drained,
        ))
        if failure is error:
            raise
        raise failure from None


def check_renewed_identity(proxy_port, port, root, expected):
    context = ssl.create_default_context(cafile=root / "trusted.pem")
    connection = HTTPSConnection("127.0.0.1", proxy_port, context=context, timeout=5)
    connection.set_tunnel(DNS_A, port)
    try:
        connection.request("GET", "/mattermost/api/v4/users/me",
                           headers={"Host": f"{DNS_A}:{port}", "Authorization": "Bearer fixture-a-renewed"})
        response = connection.getresponse()
        if response.status != 200 or json.load(response) != expected:
            raise RuntimeError("DNS HTTPS renewed /users/me did not confirm the exact A identity")
    finally:
        connection.close()


def run(test_binary, mode="dispatch"):
    if mode != "same-dns-https":
        return run_fixture(test_binary, mode)
    progress = ConnectProgress()
    try:
        return run_fixture(Path(test_binary).resolve(strict=True), mode, progress)
    except Exception:
        # Rust captures the fixture's stderr. Emit only the fixed receipt after
        # both context managers finish, even when the child reports an error.
        print(progress.single_failure(os.environ), file=sys.stderr, flush=True)
        raise RuntimeError("Single-installation DNS HTTPS fixture failed") from None


def run_fixture(test_binary, mode, progress=None):
    requests = []
    b_signed_in = Event()
    a_signed_in = Event()
    dns_case = None
    expire = None
    a_expired = Event()
    a_renewed = Event()
    two_installation_probes = {
        "two-installations": "ordinary_https_add_and_switch_isolate_identical_ids",
        "ordinary-mfa-cancel": "ordinary_https_mfa_cancel_preserves_source_draft",
        "ordinary-login-error": "ordinary_https_add_login_error_preserves_source_draft",
    }
    dns = mode == "dns-https"
    same_dns = mode == "same-dns-https"
    revoke_b = None
    distinct_installations = dns or mode in two_installation_probes

    class Fixture(BaseHTTPRequestHandler):
        # DNS probes can reuse a TLS tunnel. A complete, length-framed
        # response leaves the client free to reuse it or close it first.
        protocol_version = "HTTP/1.1" if (dns or same_dns) else "HTTP/1.0"

        def observe_http(self, stage, endpoint=None):
            if same_dns:
                if endpoint is not None:
                    self.observed_endpoint = endpoint
                progress.observe_http(self.client_address[1],
                                      getattr(self, "observed_endpoint", "unclassified_http"), stage)

        def exact_dns_host(self):
            if not (dns or same_dns):
                return True
            host = DNS_A if same_dns or self.server.fixture_account == "a" else DNS_B
            if self.headers.get_all("Host", []) == [f"{host}:{self.server.server_port}"]:
                return True
            requests.append(("unexpected-host", None))
            self.send_error(400)
            return False

        def handle_one_request(self):
            if dns_case in ("bad-san", "bad-ca") and self.server.fixture_account == "b":
                # Any HTTP on B means the negative case failed, even before parsing.
                if self.rfile.peek(1):
                    requests.append(("unexpected-http-on-b", None))
            super().handle_one_request()

        def log_message(self, *_):
            pass

        def do_GET(self):
            path = self.path.partition("?")[0]
            endpoint = {
                "/mattermost/api/v4/websocket": "websocket",
                "/mattermost/api/v4/users/me": "rest_me",
                "/mattermost/api/v4/channels/shared-room/posts": "rest_history",
            }.get(path, "rest_other")
            self.observe_http("request", endpoint)
            if not self.exact_dns_host():
                return
            authorization = self.headers.get_all("Authorization", [])
            installation = self.server.fixture_account
            if (authorization == ["Bearer fixture-a"] and installation in (None, "a")
                    and (dns_case != "first-login" or a_signed_in.is_set())):
                account = "a"
            elif (authorization == ["Bearer fixture-a-renewed"] and a_renewed.is_set()
                    and installation == "a"):
                account = "a"
            elif (authorization == ["Bearer fixture-b"] and b_signed_in.is_set()
                  and installation in (None, "b")):
                account = "b"
            else:
                requests.append(("unexpected-authorization", None))
                self.send_error(401)
                return
            if dns_case == "trusted" and account == "a" and authorization == ["Bearer fixture-a"]:
                if self.path == "/mattermost/api/v4/users/me/teams" and expire.is_file():
                    a_expired.set()
                if a_expired.is_set():
                    requests.append(("expired", "a"))
                    self.empty_response(401)
                    return
            dispatch = mode != "dispatch" or len(requests) >= len(trusted_requests)
            renewed = authorization == ["Bearer fixture-a-renewed"]
            if same_dns and account == "b" and self.path == "/mattermost/api/v4/users/me" and revoke_b.is_file():
                requests.append(("switch-denied", "b"))
                self.observe_http("request", "rest_switch_denied")
                self.empty_response(401)
                return
            if account and self.path == "/mattermost/api/v4/users/me":
                requests.append(("renewed-me" if renewed else "me", account))
                self.reply(identities[account])
            elif account and self.path == "/mattermost/api/v4/users/me/teams":
                requests.append(("teams", account))
                if renewed:
                    requests.append(("renewed-protected-read", account))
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
                if dns or same_dns:
                    self.empty_response(503)
                else:
                    self.send_error(503)
                return True
            if path not in routes:
                return False
            requests.append((path, account))
            self.reply(routes[path])
            return True

        def do_POST(self):
            self.observe_http(
                "request", "login" if self.path == "/mattermost/api/v4/users/login" else "rest_post",
            )
            if not self.exact_dns_host():
                return
            length = int(self.headers.get("Content-Length", "0"))
            if not (0 <= length <= 4096) or self.headers.get_all("Transfer-Encoding"):
                requests.append(("unexpected-post", None))
                self.send_error(400)
                return
            try:
                body = self.rfile.read(length)
            except OSError as error:
                requests.append(("unexpected-post", None))
                raise RuntimeError("unfinished HTTPS fixture POST") from error
            if len(body) != length:
                requests.append(("unexpected-post", None))
                raise RuntimeError("truncated HTTPS fixture POST")
            if (same_dns and self.path == "/mattermost/api/v4/users/login"
                    and not self.headers.get_all("Authorization")
                    and not self.headers.get_all("Cookie") and length > 0
                    and json.loads(body) == {"login_id": "bob", "password": "fixture-password-mfa"}):
                requests.append(("add-mfa", "b"))
                self.observe_http("request", "login_mfa")
                self.reply({"id": "mfa.validate_token.authenticate.app_error"}, status=401)
                return
            if (same_dns and self.path == "/mattermost/api/v4/users/login"
                    and not self.headers.get_all("Authorization")
                    and not self.headers.get_all("Cookie") and length > 0
                    and json.loads(body) == {"login_id": "alice", "password": "fixture-password-a"}):
                requests.append(("duplicate-login", "a"))
                self.observe_http("request", "login_duplicate")
                self.reply(identities["a"], token="fixture-a-duplicate")
                return
            if (dns_case == "first-login" and self.server.fixture_account == "a"
                    and self.path == "/mattermost/api/v4/users/login"
                    and not self.headers.get_all("Authorization")
                    and not self.headers.get_all("Cookie") and length > 0
                    and not a_signed_in.is_set()
                    and json.loads(body) == {"login_id": "alice", "password": "fixture-password-a"}):
                requests.append(("first-login", "a"))
                a_signed_in.set()
                self.reply(identities["a"], token="fixture-a")
                return
            if (dns_case == "trusted" and self.server.fixture_account == "a"
                    and self.path == "/mattermost/api/v4/users/login"
                    and not self.headers.get_all("Authorization")
                    and not self.headers.get_all("Cookie") and length > 0
                    and a_expired.is_set() and not a_renewed.is_set()
                    and json.loads(body) == {"login_id": "alice", "password": "fixture-password-renewed"}):
                requests.append(("renew", "a"))
                a_renewed.set()
                self.reply(identities["a"], token="fixture-a-renewed")
                return
            if (self.server.fixture_account in (None, "b")
                    and self.path == "/mattermost/api/v4/users/login"
                    and not self.headers.get_all("Authorization")
                    and not self.headers.get_all("Cookie") and length > 0
                    and json.loads(body) == {
                        "login_id": "alice" if distinct_installations else "bob",
                        "password": "fixture-password-b",
                    }):
                requests.append(("login", "b"))
                self.observe_http("request", "login_add")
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

        def empty_response(self, status):
            self.observe_http("headers")
            self.send_response(status)
            self.send_header("Content-Length", "0")
            self.end_headers()
            self.observe_http("written")

        def send_error(self, *args, **kwargs):
            self.observe_http("headers")
            super().send_error(*args, **kwargs)
            self.observe_http("written")

        def reply(self, payload, token=None, status=200):
            data = json.dumps(payload).encode()
            self.observe_http("headers")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            if token:
                self.send_header("Token", token)
            self.end_headers()
            self.observe_http("body")
            self.wfile.write(data)
            self.observe_http("written")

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
        dns_contexts = named_tls_contexts(root) if dns or same_dns else None
        expire = root / "expire-a"
        revoke_b = root / "revoke-b"

        def run_case(trust, name, case=None):
            nonlocal dns_case
            dns_case = case
            requests.clear()
            b_signed_in.clear()
            a_signed_in.clear()
            env = os.environ.copy()
            env.pop("SSL_CERT_DIR", None)
            env["SSL_CERT_FILE"] = str(root / ("trusted.pem" if trust == "trusted" else "unrelated.pem"))
            env["POSTROOM_TEST_TLS_TRUST"] = trust
            if dns or same_dns:
                for key in list(env):
                    if key.lower() in {"http_proxy", "https_proxy", "all_proxy", "no_proxy"}:
                        del env[key]
            if same_dns:
                env["POSTROOM_TEST_SAME_DNS_REVOKE_B"] = str(revoke_b)
            if dns:
                expire.unlink(missing_ok=True)
                a_expired.clear()
                a_renewed.clear()
                env.update(POSTROOM_TEST_DNS_CASE=case,
                           POSTROOM_TEST_DNS_EXPIRE=str(expire))
            cert_case = "trusted" if case == "first-login" else case
            left_tls, right_tls = (dns_contexts[0], dns_contexts[1][cert_case]) if dns else (tls, tls)
            if same_dns:
                left_tls = dns_contexts[0]
            refusal = CertificateRefusal(case) if case in CertificateRefusal.ALERTS else None
            with run_case_tls_servers(progress) as start_tls:
                port = start_tls("A", Fixture, left_tls, "a" if distinct_installations else None)
                host = DNS_A if dns or same_dns else ("localhost" if mode == "dispatch" else "127.0.0.1")
                env["POSTROOM_TEST_HTTPS_INSTALLATION"] = f"https://{host}:{port}/mattermost"
                if distinct_installations:
                    peer = start_tls("B", Fixture, right_tls, "b", refusal)
                    host = DNS_B if dns else "127.0.0.1"
                    env["POSTROOM_TEST_HTTPS_SECOND_INSTALLATION"] = f"https://{host}:{peer}/mattermost"
                if dns or same_dns:
                    if same_dns:
                        progress.phase = "child_and_connect"
                    probe_named_child(
                        test_binary, env, name, port, peer if dns else None,
                        case if dns else "same-installation", progress=progress,
                    )
                else:
                    probe(test_binary, env, name)
                if case == "trusted" and a_renewed.is_set():
                    # Password login gets identity from its response. A fresh
                    # proxy keeps our /users/me request out of the child evidence.
                    with named_https_proxy(port, peer) as (proxy_port, identity_routes, identity_refused):
                        check_renewed_identity(proxy_port, port, root, identities["a"])
                    if identity_refused.is_set() or identity_routes != {f"{DNS_A}:{port}"}:
                        raise RuntimeError("DNS HTTPS renewed /users/me used an unexpected CONNECT route")
            # No listener or handler can add an entry beyond this point.
            if same_dns:
                progress.phase = "http_journal"
            reject_unexpected_requests(requests)
            if refusal is not None:
                refusal.verify()
            return requests.copy()

        if same_dns:
            journal = run_case("trusted", "add_callbacks::same_dns_https_add_rejects_duplicate_and_switches_distinct_users")
            if [entry for entry in journal if entry[0] in ("add-mfa", "duplicate-login", "login")] != [
                    ("add-mfa", "b"), ("duplicate-login", "a"), ("login", "b")]:
                raise RuntimeError("Expected MFA cancellation, duplicate account rejection and one B login")
            added = journal.index(("login", "b"))
            before, after = journal[:added], journal[added + 1:]
            if ("me", "a") not in before or any(account == "b" and kind != "add-mfa" for kind, account in before):
                raise RuntimeError("B received an authenticated request before Login")
            b_reads = [index for index, entry in enumerate(after) if entry == ("channels/shared-room/posts", "b")]
            if ("me", "b") not in after or not b_reads or ("me", "a") not in after[b_reads[0] + 1:]:
                raise RuntimeError("Expected B's exact authenticated room and a verified return to A")
            denied = [i for i, entry in enumerate(after) if entry == ("switch-denied", "b")]
            if not denied or ("me", "a") not in after[b_reads[0] + 1:denied[0]]:
                raise RuntimeError("Expected a B credential refusal after the verified return to A")
            return
        if dns:
            selector = "startup_handoff::dns_https_add_switch_and_reject_bad_peer_certificates"
            journal = run_case("trusted", selector, "trusted")
            if journal.count(("login", "b")) != 1:
                raise RuntimeError("DNS HTTPS must authenticate B once")
            start = journal.index(("login", "b"))
            if ("me", "a") not in journal[:start] or any(account == "b" for _, account in journal[:start]):
                raise RuntimeError("DNS HTTPS must verify A before B")
            if not {("me", "b"), ("channels/shared-room/posts", "b"), ("me", "a")} <= set(journal[start + 1:]):
                raise RuntimeError("DNS HTTPS did not verify both installations after Add")
            verify_dns_reauth(journal, start)
            first = run_case("trusted", selector, "first-login")
            if (not first or first[0] != ("first-login", "a")
                    or first.count(("first-login", "a")) != 1
                    or first.count(("login", "b")) != 1):
                raise RuntimeError("DNS HTTPS must start from a single manual Login of A")
            added = first.index(("login", "b"))
            if (("me", "a") not in first[1:added] or any(account == "b" for _, account in first[:added])
                    or not {("me", "a"), ("me", "b"), ("channels/shared-room/posts", "b")} <= set(first[added + 1:])):
                raise RuntimeError("DNS HTTPS first Login did not establish the verified account pair")
            for case in ("bad-san", "bad-ca"):
                journal = run_case("trusted", selector, case)
                if ("me", "a") not in journal or any(account != "a" for _, account in journal):
                    raise RuntimeError("TLS refusal must leave only A authenticated")
            return
        if distinct_installations:
            journal = run_case("trusted", f"startup_handoff::{two_installation_probes[mode]}")
            logins = [i for i, request in enumerate(journal) if request == ("login", "b")]
            if len(logins) != 1 or ("me", "a") not in journal[:logins[0]]:
                raise RuntimeError("A must resume before the single login on B")
            before, after = journal[:logins[0]], journal[logins[0] + 1:]
            if any(account == "b" for _, account in before):
                raise RuntimeError("B received a request before its login")
            if mode == "two-installations":
                if not {("me", "b"), ("channels/shared-room/posts", "b"), ("me", "a")} <= set(after):
                    raise RuntimeError("missing account-scoped reads after adding B")
            elif any(account == "b" for _, account in after) or b_signed_in.is_set():
                raise RuntimeError("B must not obtain a session, read a channel or receive a post")
            return
        if mode == "mfa-cancel":
            journal = run_case("trusted", "mfa_cancel::https_mfa_cancel_persists_an_edit_accepted_before_add")
            if journal.count(("login", "b")) != 1 or ("me", "b") in journal:
                raise RuntimeError("MFA Cancel must leave B unverified")
            return
        if mode == "startup-handoff":
            journal = run_case("trusted", "startup_handoff::ordinary_numeric_https_resume_transfers_to_add")
            if journal.count(("me", "a")) < 2:
                raise RuntimeError("Resume and managed Add must each verify A")
            if any(account != "a" or kind == "login" for kind, account in journal):
                raise RuntimeError("ordinary handoff must leave only A authenticated")
            return
        if mode == "add":
            journal = run_case("trusted", "add_callbacks::https_add_then_switch_back_through_account_callbacks")
            logins = [i for i, (kind, _) in enumerate(journal) if kind == "login"]
            if len(logins) != 1 or ("me", "a") not in journal[:logins[0]]:
                raise RuntimeError("Add must authenticate B once after verifying A")
            if ("me", "b") in journal[:logins[0]] or ("me", "b") not in journal[logins[0]:]:
                raise RuntimeError("B must become available through the Add login")
            if ("me", "a") not in journal[logins[0]:]:
                raise RuntimeError("A was not reverified after Add")
            return
        for case, expected in (("untrusted", []), ("trusted", trusted_requests)):
            journal = run_case(case, "https_transport_and_dispatch_preserve_two_drafts_on_one_installation")
            if journal[:len(expected)] != expected or (case == "untrusted" and journal):
                raise RuntimeError(f"unexpected REST requests during {case} probe")
            if case == "trusted":
                dispatched = journal[len(expected):]
                if [account for kind, account in dispatched if kind == "me"] != ["a", "b", "a"]:
                    raise RuntimeError("dispatcher did not verify A, B and A in order")
                if not {("users/me/channels", "a"), ("users/me/channels", "b")} <= set(dispatched):
                    raise RuntimeError("missing account-scoped dispatcher directory reads")
            print(f"{case}: passed")


def probe(test_binary, env, name):
    result = subprocess.run(
        [str(test_binary), "--exact", "--ignored", f"controller::send_tests::https_accounts::{name}"],
        env=env, text=True, capture_output=True, timeout=40,
    )
    if name == "add_callbacks::same_dns_https_add_rejects_duplicate_and_switches_distinct_users":
        for line in result.stderr.splitlines():
            if line in ("D01_ACCOUNTS_REFRESH_HELD_OLD_STOP_READY", "D01_ACCOUNTS_REFRESH_PUBLISHED_BEFORE_STOP"):
                print(line, file=sys.stderr, flush=True)
    if result.returncode or "1 passed" not in result.stdout:
        raise RuntimeError(f"{name} probe failed\n{result.stdout}{result.stderr}")


def check_drain():
    with tempfile.TemporaryDirectory(prefix="postroom-https-drain-") as temp:
        root = Path(temp)
        certificates(root)
        tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        tls.load_cert_chain(root / "server.pem", root / "server.key")
        client_tls = ssl.create_default_context(cafile=root / "trusted.pem")
        body = b'{"message":"late fixture POST"}'

        for already_accepted in (False, True):
            received, closing, release = Event(), Event(), Event()
            journal = []

            class HeldPost(BaseHTTPRequestHandler):
                def log_message(self, *_):
                    pass

                def do_POST(self):
                    assert self.rfile.read(int(self.headers["Content-Length"])) == body
                    received.set()
                    if not release.wait(5):
                        raise RuntimeError("timed out waiting to log the held POST")
                    journal.append(("unexpected-post", None))
                    self.send_response(204)
                    self.end_headers()

            class ObservedServer(DrainingServer):
                def server_close(self):
                    closing.set()
                    super().server_close()

            server = ObservedServer(HeldPost, tls)
            with socket.create_connection(server.server_address, timeout=5) as raw:
                def send():
                    with client_tls.wrap_socket(raw, server_hostname="127.0.0.1") as client:
                        client.sendall(
                            b"POST /mattermost/api/v4/posts HTTP/1.1\r\nHost: localhost\r\n"
                            + f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
                            + body
                        )
                        with client.makefile("rb") as response:
                            assert response.readline().startswith(b"HTTP/1.0 204 ")

                def finish():
                    server.drain()
                    return journal.copy()

                with ThreadPoolExecutor(max_workers=2) as tasks:
                    sent = tasks.submit(send)
                    try:
                        if already_accepted:
                            server.process_request(*server.get_request())
                            assert received.wait(5), "accepted POST did not reach its handler"
                        # Otherwise the client's TCP connection is still in the
                        # listen queue when drain begins.
                        finished = tasks.submit(finish)
                        assert closing.wait(5), "fixture did not close its listener"
                        assert received.wait(5), "drain discarded a queued POST"
                        assert not journal, "the handler must still be holding the POST"
                    finally:
                        release.set()
                    sent.result(timeout=5)
                    snapshot = finished.result(timeout=5)
                    assert snapshot == [("unexpected-post", None)]
                    try:
                        reject_unexpected_requests(snapshot)
                    except RuntimeError:
                        pass
                    else:
                        raise AssertionError("the zero-POST check accepted a late message")
            print(f"{'accepted' if already_accepted else 'queued'} POST: rejected after drain")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test_binary", type=Path, nargs="?")
    parser.add_argument("--check-drain", action="store_true")
    parser.add_argument("--mode", default="dispatch", choices=(
        "dispatch", "add", "mfa-cancel", "startup-handoff", "two-installations",
        "ordinary-mfa-cancel", "ordinary-login-error", "dns-https",
        "same-dns-https",
    ))
    args = parser.parse_args()
    if args.check_drain:
        if args.test_binary is not None:
            parser.error("--check-drain does not use a Rust test binary")
        check_drain()
    else:
        if args.test_binary is None:
            parser.error("test_binary is required")
        binary = args.test_binary if args.mode == "same-dns-https" else args.test_binary.resolve(strict=True)
        run(binary, args.mode)
