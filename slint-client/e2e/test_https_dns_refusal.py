import socket
import ssl
import tempfile
import unittest
from http.server import BaseHTTPRequestHandler
from pathlib import Path

from https_startup_gate import (
    CertificateRefusal, DNS_A, DNS_B, certificates, named_tls_contexts, running_server,
)


class DNSCertificateRefusalTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        directory = cls.enterClassContext(tempfile.TemporaryDirectory())
        cls.root = Path(directory)
        certificates(cls.root)
        _, cls.contexts = named_tls_contexts(cls.root)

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
