"""WebSocket-only outage control for installation A of the native switch smoke."""

import base64
import hashlib
import json
from select import select
from secrets import token_bytes
from socket import SHUT_RDWR
from struct import unpack
from threading import Condition


class WebSocketOutage:
    def __init__(self):
        self.changed = Condition()
        self.sockets = {}
        self.phase = "online"
        self.stopping = False
        self.cut_complete = False
        self.restored_pong = False

    def open(self, connection):
        with self.changed:
            if self.phase == "cut" or self.stopping:
                return False
            self.sockets[connection] = False
            return True

    def close(self, connection):
        with self.changed:
            del self.sockets[connection]
            self.changed.notify_all()

    def pong(self, connection):
        with self.changed:
            if self.phase == "cut" or self.stopping:
                return
            self.sockets[connection] = True
            if self.phase == "restored":
                self.restored_pong = True

    def status(self):
        with self.changed:
            live = not self.stopping and self.phase != "cut" and any(self.sockets.values())
            return dict(liveWebSocket=live, restoredWebSocket=self.phase == "restored" and live)

    def cut(self):
        with self.changed:
            if self.phase != "online" or self.stopping or not any(self.sockets.values()):
                return False
            self.phase = "cut"
            interrupted_live = False
            for connection, ready in self.sockets.items():
                try:
                    connection.shutdown(SHUT_RDWR)
                except OSError:
                    continue
                interrupted_live |= ready
            closed = self.changed.wait_for(lambda: not self.sockets, timeout=4)
            self.cut_complete = interrupted_live and closed
            return self.cut_complete

    def restore(self):
        with self.changed:
            if self.phase != "cut" or not self.cut_complete or self.stopping:
                return False
            self.phase = "restored"
            return True

    def stop(self):
        with self.changed:
            self.stopping = True
            for connection in self.sockets:
                try:
                    connection.shutdown(SHUT_RDWR)
                except OSError:
                    pass

    def evidence(self):
        return all(self.evidence_checks().values())

    def evidence_checks(self):
        with self.changed:
            return {"stopping": self.stopping, "allSocketsClosed": not self.sockets,
                    "liveSocketCut": self.cut_complete, "restoreAcknowledged": self.phase == "restored",
                    "restoredSocketPong": self.restored_pong}


def read_exact(reader, size):
    data = bytearray()
    while len(data) < size:
        chunk = reader.read(size - len(data))
        if not chunk:
            raise EOFError
        data.extend(chunk)
    return bytes(data)


def read_frame(reader):
    flags, length = read_exact(reader, 2)
    if flags not in (0x81, 0x88, 0x89, 0x8A) or not length & 128:
        raise ValueError("Unsupported fixture WebSocket frame.")
    opcode = flags & 15
    length &= 127
    if length == 126 and opcode == 1:
        length, = unpack("!H", read_exact(reader, 2))
    if length > (4096 if opcode == 1 else 125):
        raise ValueError("Oversized fixture WebSocket frame.")
    mask = read_exact(reader, 4)
    return opcode, bytes(byte ^ mask[index % 4] for index, byte in enumerate(read_exact(reader, length)))


def write_frame(writer, opcode, data):
    writer.write(bytes([128 | opcode, len(data)]) + data)


def serve_websocket(handler, outage, token):
    key = handler.headers.get("Sec-WebSocket-Key", "")
    if (handler.headers.get("Upgrade", "").lower() != "websocket"
            or handler.headers.get("Sec-WebSocket-Version") != "13"
            or not key or len(key) != 24):
        handler.reply(400, {})
        return
    connection = handler.connection
    if not outage.open(connection):
        handler.reply(503, {})
        return
    try:
        accept = base64.b64encode(
            hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
        ).decode()
        handler.close_connection = True
        handler.protocol_version = "HTTP/1.1"
        handler.send_response(101, "Switching Protocols")
        handler.send_header("Upgrade", "websocket")
        handler.send_header("Connection", "Upgrade")
        handler.send_header("Sec-WebSocket-Accept", accept)
        handler.end_headers()
        opcode, data = read_frame(handler.rfile)
        if opcode != 1 or json.loads(data) != {
            "seq": 1, "action": "authentication_challenge", "data": {"token": token},
        }:
            write_frame(handler.wfile, 1, b'{"seq_reply":1,"status":"FAIL"}')
            return
        write_frame(handler.wfile, 1, b'{"seq_reply":1,"status":"OK"}')
        challenge = token_bytes(12)
        write_frame(handler.wfile, 9, challenge)
        while select([connection], [], [], 45)[0]:
            opcode, data = read_frame(handler.rfile)
            if opcode == 8:
                write_frame(handler.wfile, 8, data)
                return
            if opcode == 9:
                write_frame(handler.wfile, 10, data)
            if opcode == 10 and data == challenge:
                outage.pong(connection)
    except (EOFError, OSError):
        # The peer, cut, or drain may close the transport.
        pass
    except ValueError:
        handler.server.observe_connection("webSocketProtocolErrors")
    finally:
        try:
            connection.shutdown(SHUT_RDWR)
        except OSError:
            pass
        outage.close(connection)
