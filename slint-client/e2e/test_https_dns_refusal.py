import json
from contextlib import redirect_stderr
from io import StringIO
import socket
import ssl
import subprocess
import sys
import tempfile
import unittest
from http.client import HTTPConnection, HTTPSConnection
from unittest.mock import patch
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Event
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import urlsplit

from https_startup_gate import (
    CertificateRefusal, DNS_A, DNS_B, certificates, named_https_proxy, named_tls_contexts, running_server,
    ConnectProgress, DrainingServer, drain_listener, probe_named_child, run, verify_child_connect_routes,
)


class DNSCertificateRefusalTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = cls.enterClassContext(tempfile.TemporaryDirectory())
        cls.root = Path(directory)
        certificates(cls.root)
        cls.a, cls.contexts = named_tls_contexts(cls.root)

    def setUp(self):
        self.http = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(handler):
                self.http.append(handler.path)
                handler.send_response(204)
                handler.end_headers()

        self.handler = Handler

    def connect(self, port, name, trust="trusted"):
        context = ssl.create_default_context(cafile=self.root / f"{trust}.pem")
        with socket.create_connection(("127.0.0.1", port), timeout=3) as sock:
            with context.wrap_socket(sock, server_hostname=name) as connection:
                connection.sendall(b"GET /probe HTTP/1.0\r\n\r\n")
                self.assertIn(b"204", connection.recv(4096))

    def test_exact_peer_certificate_alerts_without_http(self):
        for case in ("bad-san", "bad-ca"):
            with self.subTest(case=case):
                evidence = CertificateRefusal(case)
                with running_server(self.handler, self.contexts[case], "b", evidence) as port:
                    with self.assertRaises(ssl.SSLCertVerificationError):
                        self.connect(port, DNS_B)
                self.assertIn(evidence.handshakes[0][1], evidence.ALERTS[case], evidence.handshakes)
                evidence.verify()
        self.assertEqual(self.http, [])

    def test_no_attempt_is_rejected(self):
        for case in ("bad-san", "bad-ca"):
            with self.subTest(case=case):
                evidence = CertificateRefusal(case)
                with running_server(self.handler, self.contexts[case], "b", evidence):
                    pass
                with self.assertRaisesRegex(RuntimeError, "No TLS handshake"):
                    evidence.verify()
        self.assertEqual(self.http, [])

    def test_disconnect_and_wrong_sni_are_rejected(self):
        evidence = CertificateRefusal("bad-ca")
        with running_server(self.handler, self.contexts["bad-ca"], "b", evidence) as port:
            with socket.create_connection(("127.0.0.1", port), timeout=3):
                pass
            with self.assertRaises(ssl.SSLCertVerificationError):
                self.connect(port, DNS_A)
        self.assertTrue(any(name == DNS_A for name, _ in evidence.handshakes))
        with self.assertRaisesRegex(RuntimeError, "expected certificate alert"):
            evidence.verify()
        self.assertEqual(self.http, [])

    def test_wrong_alert_is_rejected(self):
        evidence = CertificateRefusal("bad-san")
        with running_server(self.handler, self.contexts["bad-ca"], "b", evidence) as port:
            with self.assertRaises(ssl.SSLCertVerificationError):
                self.connect(port, DNS_B)
        with self.assertRaisesRegex(RuntimeError, "expected certificate alert"):
            evidence.verify()
        self.assertEqual(self.http, [])

    def test_successful_handshake_and_http_are_rejected(self):
        evidence = CertificateRefusal("bad-ca")
        with running_server(self.handler, self.contexts["bad-ca"], "b", evidence) as port:
            self.connect(port, DNS_B, trust="unrelated")
        with self.assertRaisesRegex(RuntimeError, "expected certificate alert"):
            evidence.verify()
        self.assertEqual(self.http, ["/probe"])

    def test_proxy_routes_exact_hostnames_without_dns_and_preserves_tls(self):
        resolve = socket.getaddrinfo

        def numeric_only(host, *args, **kwargs):
            self.assertEqual(host, "127.0.0.1")
            return resolve(host, *args, **kwargs)

        context = ssl.create_default_context(cafile=self.root / "trusted.pem")
        for case in ("trusted", "bad-san", "bad-ca"):
            with self.subTest(case=case):
                evidence = CertificateRefusal(case) if case != "trusted" else None
                with running_server(self.handler, self.a, "a") as a_port, \
                        running_server(self.handler, self.contexts[case], "b", evidence) as b_port, \
                        named_https_proxy(a_port, b_port) as (proxy, attempted, refused), \
                        patch.object(socket, "getaddrinfo", side_effect=numeric_only):
                    for host, port in ((DNS_A, a_port), (DNS_B, b_port)):
                        connection = HTTPSConnection("127.0.0.1", proxy, context=context, timeout=3)
                        connection.set_tunnel(host, port)
                        try:
                            if host == DNS_B and evidence is not None:
                                with self.assertRaises(ssl.SSLCertVerificationError):
                                    connection.request("GET", "/probe")
                            else:
                                connection.request("GET", "/probe")
                                self.assertEqual(connection.getresponse().status, 204)
                        finally:
                            connection.close()
                    self.assertEqual(attempted, {f"{DNS_A}:{a_port}", f"{DNS_B}:{b_port}"})
                    self.assertFalse(refused.is_set())
                if evidence is not None:
                    evidence.verify()
        self.assertEqual(self.http, ["/probe"] * 4)

    def test_proxy_rejects_rebinding_and_non_connect(self):
        with named_https_proxy(12345, 12346) as (proxy, attempted, refused):
            for method, destination in (
                ("CONNECT", f"{DNS_A}:12346"),
                ("CONNECT", "127.0.0.1:12345"),
                ("GET", f"{DNS_A}:12345"),
            ):
                with self.subTest(method=method, destination=destination):
                    connection = HTTPConnection("127.0.0.1", proxy, timeout=3)
                    try:
                        connection.request(method, destination)
                        self.assertGreaterEqual(connection.getresponse().status, 400)
                    finally:
                        connection.close()
            self.assertFalse(attempted)
            self.assertTrue(refused.is_set())

    def test_late_forbidden_connect_invalidates_the_completed_child_journal(self):
        entered, closing = Event(), Event()
        parse = BaseHTTPRequestHandler.parse_request
        close = ThreadingHTTPServer.server_close

        def observe_request(handler):
            if handler.raw_requestline.startswith(b"CONNECT 127.0.0.1:"):
                entered.set()
            return parse(handler)

        def observe_close(server):
            closing.set()
            return close(server)

        context = ssl.create_default_context(cafile=self.root / "trusted.pem")
        with running_server(self.handler, self.a, "a") as a_port, \
                running_server(self.handler, self.contexts["trusted"], "b") as b_port, \
                patch.object(BaseHTTPRequestHandler, "parse_request", observe_request), \
                patch.object(ThreadingHTTPServer, "server_close", observe_close), \
                ThreadPoolExecutor(max_workers=1) as pool:
            manage = named_https_proxy(a_port, b_port)
            port, attempted, refused = manage.__enter__()
            draining = None
            try:
                for host, target in ((DNS_A, a_port), (DNS_B, b_port)):
                    client = HTTPSConnection("127.0.0.1", port, context=context, timeout=3)
                    client.set_tunnel(host, target)
                    try:
                        client.request("GET", "/probe")
                        self.assertEqual(client.getresponse().status, 204)
                    finally:
                        client.close()
                with socket.create_connection(("127.0.0.1", port), timeout=3) as late:
                    late.sendall(f"CONNECT 127.0.0.1:{a_port} HTTP/1.1\r\n".encode())
                    self.assertTrue(entered.wait(3))
                    # The old caller would already have accepted these two routes.
                    verify_child_connect_routes(attempted, refused, a_port, b_port)
                    draining = pool.submit(manage.__exit__, None, None, None)
                    self.assertTrue(closing.wait(3))
                    self.assertFalse(draining.done())
                    late.sendall(b"\r\n")
                    with late.makefile("rb") as response:
                        self.assertIn(b" 403 ", response.readline())
                    draining.result(timeout=3)
                with self.assertRaisesRegex(RuntimeError, "both exact fixture CONNECT routes"):
                    verify_child_connect_routes(attempted, refused, a_port, b_port)
            finally:
                if draining is None:
                    manage.__exit__(None, None, None)

    def test_connect_diagnostic_distinguishes_missing_routes_and_keeps_child_error(self):
        with patch("https_startup_gate.probe"):
            with self.assertRaisesRegex(RuntimeError, "both exact fixture CONNECT") as failure:
                probe_named_child("fixture", {}, "fixture", 12345, 12346, "trusted")
        self.assertEqual(failure.exception.__notes__, [
            "DNS HTTPS CONNECT: case=trusted A=missing B=missing accepted=0 finished=0 "
            "refused=none drain=complete request_method_present=no",
        ])

        primary = RuntimeError("child process failed")
        with patch("https_startup_gate.probe", side_effect=primary), patch(
            "https_startup_gate.drain_listener", side_effect=OSError("synthetic drain failure"),
        ):
            with self.assertRaises(RuntimeError) as failure:
                probe_named_child("fixture", {"REQUEST_METHOD": "synthetic"}, "fixture",
                                  12345, 12346, "trusted")
        self.assertIs(failure.exception, primary)
        self.assertIn("drain=failed request_method_present=yes", primary.__notes__[0])
        self.assertNotIn("synthetic", primary.__notes__[0])

    def test_single_installation_reports_missing_route(self):
        with patch("https_startup_gate.probe"):
            with self.assertRaisesRegex(RuntimeError, "single exact fixture CONNECT") as failure:
                probe_named_child("fixture", {}, "fixture", 12345, None, "same-installation")
        self.assertEqual(failure.exception.__notes__, [
            "DNS HTTPS CONNECT: case=same-installation A=missing B=missing accepted=0 finished=0 "
            "refused=none drain=complete request_method_present=no",
        ])

    def test_single_installation_attributes_failed_send_to_the_exact_tunnel(self):
        context = ssl.create_default_context(cafile=self.root / "trusted.pem")
        for endpoint in ("login_add", "rest_history"):
            with self.subTest(endpoint=endpoint):
                progress = ConnectProgress()
                proxy_port = None
                sendall = socket.socket.sendall

                class Handler(self.handler):
                    def do_GET(handler):
                        progress.observe_http(handler.client_address[1], endpoint, "headers")
                        super().do_GET()

                def fail_response(sock, data, *args):
                    if sock.getsockname()[1] == proxy_port:
                        with progress.lock:
                            sending_response = (endpoint, "headers") in progress.http_peers.values()
                        if sending_response:
                            raise BrokenPipeError("private synthetic detail")
                    return sendall(sock, data, *args)

                def child(_binary, env, _name):
                    nonlocal proxy_port
                    proxy_port = urlsplit(env["HTTPS_PROXY"]).port
                    client = HTTPSConnection("127.0.0.1", proxy_port, context=context, timeout=3)
                    client.set_tunnel(DNS_A, a_port)
                    try:
                        client.request("GET", "/probe")
                        with self.assertRaises(OSError):
                            client.getresponse()
                    finally:
                        client.close()

                with running_server(Handler, self.a, "a") as a_port, \
                        patch("https_startup_gate.probe", child), \
                        patch.object(socket.socket, "sendall", fail_response):
                    with self.assertRaisesRegex(RuntimeError, "single exact fixture CONNECT") as failure:
                        probe_named_child("fixture", {}, "fixture", a_port, None,
                                          "same-installation", progress=progress)
                note, = failure.exception.__notes__
                self.assertIn("refused=relay_failed", note)
                self.assertIn("broken_pipe/relay_send/upstream_to_client/", note)
                self.assertIn(f"/last_http/{endpoint}/headers", note)
                self.assertNotIn("private synthetic detail", note)
                evidence = progress.single_failure({})
                self.assertIn("route=exact relay=failed", evidence)
                self.assertIn(f"last_http={endpoint}/headers", evidence)

    def test_single_installation_rejects_extra_route_after_successful_tls(self):
        context = ssl.create_default_context(cafile=self.root / "trusted.pem")
        for extra in [False, True]:
            with self.subTest(extra=extra), running_server(self.handler, self.a, "a") as a_port:
                def child(_binary, env, _name):
                    proxy = urlsplit(env["HTTPS_PROXY"])
                    client = HTTPSConnection(proxy.hostname, proxy.port, context=context, timeout=3)
                    client.set_tunnel(DNS_A, a_port)
                    try:
                        client.request("GET", "/probe")
                        response = client.getresponse()
                        self.assertEqual(response.status, 204)
                        response.read()
                    finally:
                        client.close()
                    if extra:
                        with socket.create_connection((proxy.hostname, proxy.port), timeout=3) as raw:
                            raw.sendall(f"CONNECT {DNS_B}:{a_port} HTTP/1.1\r\n\r\n".encode())
                            with raw.makefile("rb") as response:
                                self.assertIn(b" 403 ", response.readline())

                with patch("https_startup_gate.probe", child):
                    if extra:
                        with self.assertRaisesRegex(RuntimeError, "single exact fixture CONNECT") as failure:
                            probe_named_child("fixture", {}, "fixture", a_port, None, "same-installation")
                        note, = failure.exception.__notes__
                        self.assertIn("A=finished B=missing", note)
                        self.assertIn("refused=http_rejected,wrong_authority drain=complete", note)
                        self.assertNotIn(f"{DNS_B}:{a_port}", note)
                    else:
                        probe_named_child("fixture", {}, "fixture", a_port, None, "same-installation")

    def test_single_installation_failure_survives_outer_runner_capture(self):
        fixture = Path(__file__).with_name("https_startup_gate.py")
        outer = """
from pathlib import Path
import subprocess
import sys

source = Path(sys.argv[1]).read_text(encoding="utf-8")
result = subprocess.run(
    [sys.executable, "-I", "-c", source, sys.argv[2], "--mode", "same-dns-https"],
    capture_output=True, text=True, timeout=30,
)
assert result.returncode != 0
print("TLS fixture exited with failure:")
print(result.stdout + result.stderr, end="")
raise SystemExit(101)
"""
        child = """#!/usr/bin/env python3
from http.client import HTTPSConnection
import os
from pathlib import Path
import ssl
import sys
from urllib.parse import urlsplit

case = Path(__file__).name
if case != "missing":
    proxy = urlsplit(os.environ["HTTPS_PROXY"])
    endpoint = urlsplit(os.environ["POSTROOM_TEST_HTTPS_INSTALLATION"])
    context = ssl.create_default_context(cafile=os.environ["SSL_CERT_FILE"])
    connection = HTTPSConnection(proxy.hostname, proxy.port, context=context, timeout=3)
    connection.set_tunnel(endpoint.hostname, endpoint.port)
    try:
        connection.request("GET", "/mattermost/api/v4/users/me",
                           headers={"Host": endpoint.netloc, "Authorization": "Bearer fixture-a",
                                    "X-Synthetic-Probe": "private-header-marker"})
        response = connection.getresponse()
        assert response.status == 200
        assert b"alice" in response.read()
    finally:
        connection.close()
if case == "child-error":
    print("private child stdout")
    print("private child stderr", file=sys.stderr)
    print("D01_ACCOUNTS_REFRESH_HELD_OLD_STOP_READY", file=sys.stderr)
    print("D01_ACCOUNTS_REFRESH_PUBLISHED_BEFORE_STOP private suffix", file=sys.stderr)
    raise SystemExit(5)
print("1 passed")
"""
        expected = {
            "missing": "phase=child_and_connect child=passed route=mismatch relay=no_error_observed "
                       "last_http=unobserved/unobserved",
            "child-error": "phase=child_and_connect child=failed route=exact relay=no_error_observed "
                           "last_http=rest_me/written",
            "journal": "phase=http_journal child=passed route=exact relay=no_error_observed "
                       "last_http=rest_me/written",
        }
        with tempfile.TemporaryDirectory() as scratch:
            for case, fields in expected.items():
                with self.subTest(case=case):
                    executable = Path(scratch) / case
                    executable.write_text(child, encoding="utf-8")
                    executable.chmod(0o700)
                    result = subprocess.run(
                        [sys.executable, "-I", "-c", outer, str(fixture), str(executable)],
                        capture_output=True, text=True, timeout=35,
                    )
                    self.assertEqual(result.returncode, 101, result.stdout + result.stderr)
                    log = result.stdout
                    line, = [line for line in log.splitlines() if line.startswith("DNS HTTPS CONNECT:")]
                    self.assertIn(fields, line)
                    self.assertIn("tls_drain=complete", line)
                    self.assertIn(" drain=complete ", line)
                    self.assertLess(log.index(line), log.index("RuntimeError:"))
                    for private in ("private child", "private-header-marker", "fixture-a", scratch):
                        self.assertNotIn(private, log)
                    if case == "child-error":
                        self.assertIn("D01_ACCOUNTS_REFRESH_HELD_OLD_STOP_READY\n", log)
                        self.assertNotIn("D01_ACCOUNTS_REFRESH_PUBLISHED_BEFORE_STOP", log)

    def test_single_installation_reports_each_drain_on_child_failure(self):
        for tls, proxy in ((True, False), (False, True), (True, True)):
            with self.subTest(tls=tls, proxy=proxy):
                def drain(server):
                    drain_listener(server)
                    failing = tls if isinstance(server, DrainingServer) else proxy
                    if failing:
                        raise OSError("private drain detail")

                output = StringIO()
                with redirect_stderr(output), patch("https_startup_gate.probe", side_effect=RuntimeError("private child")), \
                        patch("https_startup_gate.drain_listener", drain):
                    with self.assertRaisesRegex(RuntimeError, "Single-installation DNS HTTPS fixture failed"):
                        run(sys.executable, "same-dns-https")
                line = output.getvalue()
                self.assertIn("phase=child_and_connect child=failed", line)
                self.assertIn(f"tls_drain={'failed' if tls else 'complete'} ", line)
                self.assertIn(f" drain={'failed' if proxy else 'complete'} ", line)
                self.assertNotIn("private", line)

    def test_case_tls_drain_preserves_primary_error_and_closes_both_servers(self):
        for kind in ("child", "connect", "drain-only"):
            with self.subTest(kind=kind):
                primary = RuntimeError("child process failed") if kind == "child" else None
                drained = []
                real_drain = DrainingServer.drain
                failing_slots = {"a"} if kind == "drain-only" else {"a", "b"}

                def inject_drain_failure(server):
                    drained.append(server)
                    slot = server.fixture_account
                    if kind != "drain-only" or slot not in failing_slots:
                        real_drain(server)
                    if slot in failing_slots:
                        raise RuntimeError("fixture TLS handler failed") from ValueError("private marker")

                def reuse_certificates(root):
                    for name in ("server.pem", "server.key"):
                        (root / name).write_bytes((self.root / name).read_bytes())

                with patch("https_startup_gate.certificates", reuse_certificates), patch(
                    "https_startup_gate.named_tls_contexts", return_value=(self.a, self.contexts),
                ), patch("https_startup_gate.probe", side_effect=primary), patch.object(
                    DrainingServer, "drain", inject_drain_failure,
                ):
                    if kind == "drain-only":
                        with patch("https_startup_gate.verify_child_connect_routes"):
                            with self.assertRaises(RuntimeError) as failure:
                                run("fixture", "dns-https")
                    else:
                        with self.assertRaises(RuntimeError) as failure:
                            run("fixture", "dns-https")

                self.assertEqual([server.fixture_account for server in drained], ["b", "a"])
                self.assertTrue(all(server.socket.fileno() == -1 for server in drained))
                error = failure.exception
                if kind == "drain-only":
                    self.assertEqual(str(error), "HTTPS fixture TLS drain failed: A")
                    self.assertIsNone(error.__cause__)
                else:
                    if primary is not None:
                        self.assertIs(error, primary)
                    else:
                        self.assertIn("both exact fixture CONNECT routes", str(error))
                    self.assertTrue(error.__notes__[0].startswith("DNS HTTPS CONNECT: case=trusted"))
                    self.assertEqual(error.__notes__[1], "HTTPS fixture TLS drain failed: A,B")
                    self.assertNotIn("private marker", repr(error.__notes__))

    def test_independent_identity_cannot_fill_a_missing_child_route(self):
        attempted = {f"{DNS_B}:12346"}
        with self.assertRaises(RuntimeError):
            verify_child_connect_routes(attempted, Event(), 12345, 12346)

    def test_dns_fixture_drains_complete_tls_exchanges_across_expiry(self):
        def child(_binary, env, _name):
            case = env["POSTROOM_TEST_DNS_CASE"]
            proxy = urlsplit(env["HTTPS_PROXY"])
            context = ssl.create_default_context(cafile=env["SSL_CERT_FILE"])

            def open_fixture(key):
                endpoint = urlsplit(env[key])
                connection = HTTPSConnection(proxy.hostname, proxy.port, context=context, timeout=3)
                connection.set_tunnel(endpoint.hostname, endpoint.port)
                return connection, endpoint.netloc

            def reject_peer(authority):
                # Drive the real client alert, then close only the write side.
                # Python's HTTPSConnection would drop the socket on a failed
                # handshake and can reset it with TLS records still queued.
                with socket.create_connection((proxy.hostname, proxy.port), timeout=3) as raw:
                    raw.sendall(f"CONNECT {authority} HTTP/1.1\r\n\r\n".encode())
                    with raw.makefile("rb") as headers:
                        self.assertEqual(headers.readline().split()[1:2], [b"200"])
                        for line in headers:
                            if line == b"\r\n":
                                break
                        else:
                            self.fail("incomplete CONNECT headers")
                    incoming, outgoing = ssl.MemoryBIO(), ssl.MemoryBIO()
                    tls = context.wrap_bio(incoming, outgoing, server_hostname=DNS_B)
                    with self.assertRaises(ssl.SSLCertVerificationError):
                        while True:
                            try:
                                tls.do_handshake()
                            except ssl.SSLWantReadError:
                                raw.sendall(outgoing.read())
                                data = raw.recv(65536)
                                self.assertTrue(data, "TLS peer closed before certificate validation")
                                incoming.write(data)
                            else:
                                self.fail("TLS accepted the invalid certificate")
                    alert = outgoing.read()
                    self.assertTrue(alert, "TLS verification did not produce an alert")
                    raw.sendall(alert)
                    raw.shutdown(socket.SHUT_WR)
                    while raw.recv(65536):
                        pass

            def request(endpoint, path, *, token=None, login=None, status=200):
                connection, host = endpoint
                headers = {"Host": host}
                if token:
                    headers["Authorization"] = f"Bearer {token}"
                payload = None
                if login:
                    headers["Content-Type"] = "application/json"
                    payload = json.dumps({"login_id": "alice", "password": login})
                connection.request("POST" if login else "GET",
                                   f"/mattermost/api/v4/{path}", payload, headers)
                response = connection.getresponse()
                self.assertEqual(response.version, 11)
                self.assertEqual(response.status, status)
                data = response.read()
                self.assertEqual(response.getheader("Content-Length"), str(len(data)))
                if status == 401:
                    self.assertEqual(data, b"")
                    return
                self.assertEqual(json.loads(data), {
                    "users/me": {"id": "shared-user", "username": "alice"},
                    "users/login": {"id": "shared-user", "username": "alice"},
                    "channels/shared-room/posts": {"order": [], "posts": {}},
                    "users/me/teams": [{"id": "shared-team", "name": "shared-team", "display_name": ""}],
                }[path])
                if login:
                    self.assertIsNotNone(response.getheader("Token"))

            a = open_fixture("POSTROOM_TEST_HTTPS_INSTALLATION")
            b = open_fixture("POSTROOM_TEST_HTTPS_SECOND_INSTALLATION")
            try:
                if case == "first-login":
                    request(a, "users/login", login="fixture-password-a")
                request(a, "users/me", token="fixture-a")
                a_socket = a[0].sock
                self.assertIsNotNone(a_socket)
                if case in ("bad-san", "bad-ca"):
                    reject_peer(b[1])
                    return
                request(b, "users/login", login="fixture-password-b")
                request(b, "users/me", token="fixture-b")
                request(b, "channels/shared-room/posts", token="fixture-b")
                request(a, "users/me", token="fixture-a")
                if case == "trusted":
                    Path(env["POSTROOM_TEST_DNS_EXPIRE"]).touch()
                    request(a, "users/me/teams", token="fixture-a", status=401)
                    self.assertIs(a[0].sock, a_socket)
                    request(a, "users/login", login="fixture-password-renewed")
                    request(a, "users/me/teams", token="fixture-a-renewed")
                self.assertIs(a[0].sock, a_socket)
            finally:
                b[0].close()
                a[0].close()

        with patch("https_startup_gate.probe", side_effect=child) as probe:
            run("fixture", "dns-https")
        self.assertEqual(probe.call_count, 4)
