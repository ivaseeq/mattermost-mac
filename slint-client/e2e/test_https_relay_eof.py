"""Deterministic TCP relay checks for the synthetic CONNECT proxy."""

from contextlib import ExitStack, contextmanager
import errno
import socket
import struct
from http.server import ThreadingHTTPServer
from threading import Event, local
import unittest
from unittest.mock import patch

from https_startup_gate import ConnectProgress, DNS_A, named_https_proxy

CLIENT_BYTES = b"first\x00from-client\xff" * 128
UPSTREAM_TAIL = b"after-client-eof\x00from-upstream\xfe" * 128


def read_to_eof(sock):
    data = bytearray()
    while chunk := sock.recv(16384):
        data.extend(chunk)
    return bytes(data)


@contextmanager
def exchange(*, shutdown_error=None, partial_error=False, idle=False, progress=None):
    eofs = []
    half_closes = []
    entered_select = Event()
    release_select = Event()
    injected = Event()
    proxy_sockets = {}
    cleanup = local()
    close_request = ThreadingHTTPServer.shutdown_request
    connect = socket.socket.connect
    recv = socket.socket.recv
    sendall = socket.socket.sendall
    shutdown = socket.socket.shutdown

    with ExitStack() as stack:
        listener = stack.enter_context(socket.socket())
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(4)
        upstream_address = listener.getsockname()
        proxy_port = None

        def observe_connect(sock, address):
            connect(sock, address)
            if address == upstream_address:
                proxy_sockets[sock] = "upstream"

        def side(sock):
            if sock in proxy_sockets:
                return proxy_sockets[sock]
            try:
                if sock.getsockname() == ("127.0.0.1", proxy_port):
                    proxy_sockets[sock] = "client"
                    return "client"
            except OSError:
                pass
            return None

        def observe_close_request(server, request):
            # Socketserver also shuts down the connection after the relay returns.
            # Only inject into the relay's own half-close.
            cleanup.active = True
            try:
                return close_request(server, request)
            finally:
                cleanup.active = False

        def observe_recv(sock, count, *args):
            origin = side(sock)
            result = recv(sock, count, *args)
            if origin is not None and not result:
                eofs.append(origin)
            if origin == "client" and partial_error and len(result) == 1:
                result += recv(sock, 1)
            return result

        def observe_shutdown(sock, how):
            target = side(sock)
            if target is not None and how == socket.SHUT_WR and not getattr(cleanup, "active", False):
                half_closes.append((target, tuple(eofs)))
                if target == shutdown_error:
                    injected.set()
                    raise OSError(errno.ENOTCONN, "synthetic half-close failure")
            return shutdown(sock, how)

        def observe_sendall(sock, data, *args):
            if partial_error and side(sock) == "upstream":
                if len(data) < 2:
                    raise AssertionError("expected an unfinished sendall")
                sendall(sock, data[:1], *args)
                injected.set()
                raise BrokenPipeError(errno.EPIPE, "synthetic after one forwarded byte")
            return sendall(sock, data, *args)

        def idle_select(*_):
            entered_select.set()
            if not release_select.wait(3):
                raise AssertionError("test failed to release idle select")
            if eofs:
                raise AssertionError("the idle control must end before EOF")
            return [], [], []

        stack.enter_context(patch.object(ThreadingHTTPServer, "shutdown_request", observe_close_request))
        stack.enter_context(patch.object(socket.socket, "connect", observe_connect))
        stack.enter_context(patch.object(socket.socket, "recv", observe_recv))
        stack.enter_context(patch.object(socket.socket, "shutdown", observe_shutdown))
        stack.enter_context(patch.object(socket.socket, "sendall", observe_sendall))
        if idle:
            stack.enter_context(patch("https_startup_gate.select", idle_select))
        upstream_port = upstream_address[1]
        proxy_port, attempted, refused = stack.enter_context(named_https_proxy(upstream_port, 0, progress))
        client = stack.enter_context(socket.create_connection(("127.0.0.1", proxy_port), timeout=4))
        route = f"{DNS_A}:{upstream_port}"
        client.sendall(f"CONNECT {route} HTTP/1.1\r\n\r\n".encode())
        upstream, _ = listener.accept()
        stack.enter_context(upstream)
        upstream.settimeout(4)
        with client.makefile("rb") as headers:
            status = headers.readline().split()
            if status[1:2] != [b"200"]:
                raise AssertionError("fixture CONNECT did not establish")
            for line in headers:
                if line == b"\r\n":
                    break
            else:
                raise AssertionError("incomplete CONNECT response")

        try:
            yield client, upstream, eofs, half_closes, entered_select, release_select, injected, refused
        finally:
            release_select.set()
        if attempted != {route}:
            raise AssertionError("fixture used an unexpected CONNECT route")


class RelayEofTests(unittest.TestCase):
    def assert_full_exchange(self, *, last_shutdown_error):
        shutdown_error = "client" if last_shutdown_error else None
        with exchange(shutdown_error=shutdown_error) as connection:
            client, upstream, eofs, half_closes, _, _, injected, refused = connection
            client.sendall(CLIENT_BYTES)
            client.shutdown(socket.SHUT_WR)
            self.assertEqual(read_to_eof(upstream), CLIENT_BYTES)
            self.assertEqual(eofs, ["client"])

            upstream.sendall(UPSTREAM_TAIL)
            upstream.shutdown(socket.SHUT_WR)
            self.assertEqual(read_to_eof(client), UPSTREAM_TAIL)
        self.assertEqual(eofs, ["client", "upstream"])
        self.assertEqual(
            half_closes,
            [("upstream", ("client",)), ("client", ("client", "upstream"))],
        )
        self.assertEqual(injected.is_set(), last_shutdown_error)
        self.assertFalse(refused.is_set(), "the complete relay was marked as failed")

    def test_client_eof_preserves_upstream_binary_tail(self):
        self.assert_full_exchange(last_shutdown_error=False)

    def test_last_not_connected_after_both_eofs_preserves_full_exchange(self):
        self.assert_full_exchange(last_shutdown_error=True)

    def test_not_connected_after_only_client_eof_still_fails(self):
        with exchange(shutdown_error="upstream") as connection:
            client, upstream, eofs, half_closes, _, _, injected, refused = connection
            client.sendall(CLIENT_BYTES)
            client.shutdown(socket.SHUT_WR)
            self.assertEqual(read_to_eof(upstream), CLIENT_BYTES)
            self.assertEqual(read_to_eof(client), b"")
        self.assertTrue(injected.is_set())
        self.assertEqual(eofs, ["client"])
        self.assertEqual(half_closes, [("upstream", ("client",))])
        self.assertTrue(refused.is_set(), "the other EOF had not been observed")

    def test_partial_sendall_is_not_a_complete_relay(self):
        progress = ConnectProgress()
        with exchange(partial_error=True, progress=progress) as connection:
            client, upstream, eofs, _, _, _, injected, refused = connection
            client.sendall(CLIENT_BYTES)
            self.assertEqual(read_to_eof(upstream), CLIENT_BYTES[:1])
        self.assertTrue(injected.is_set())
        self.assertEqual(eofs, [])
        self.assertTrue(refused.is_set(), "relay accepted a truncated transfer")
        self.assertIn(
            "handler=A/broken_pipe/relay_send/client_to_upstream/none/serving",
            progress.format(request_method_present=False, drained=True),
        )

    def test_abortive_close_after_a_forwarded_prefix_is_rejected(self):
        for direction in ("client_to_upstream", "upstream_to_client"):
            with self.subTest(direction=direction):
                progress = ConnectProgress()
                with exchange(progress=progress) as connection:
                    client, upstream, eofs, _, _, _, _, refused = connection
                    source, target = ((client, upstream) if direction == "client_to_upstream"
                                      else (upstream, client))
                    source.sendall(CLIENT_BYTES[:8])
                    with target.makefile("rb") as received:
                        self.assertEqual(received.read(8), CLIENT_BYTES[:8])
                    source.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
                    source.close()
                    self.assertEqual(read_to_eof(target), b"")
                self.assertEqual(eofs, [])
                self.assertTrue(refused.is_set())
                evidence = progress.format(request_method_present=False, drained=True)
                self.assertIn(f"handler=A/connection_reset/relay_recv/{direction}/none/", evidence)

    def test_no_readiness_before_eof_is_not_a_complete_relay(self):
        progress = ConnectProgress()
        with exchange(idle=True, progress=progress) as connection:
            client, _, eofs, _, entered_select, release_select, _, refused = connection
            self.assertTrue(entered_select.wait(3))
            self.assertEqual(eofs, [])
            release_select.set()
            self.assertEqual(read_to_eof(client), b"")
        self.assertEqual(eofs, [])
        self.assertTrue(refused.is_set(), "relay accepted an exit without EOF")
        self.assertIn(
            "handler=A/no_readiness/relay_select/none/none/serving",
            progress.format(request_method_present=False, drained=True),
        )


if __name__ == "__main__":
    unittest.main()
