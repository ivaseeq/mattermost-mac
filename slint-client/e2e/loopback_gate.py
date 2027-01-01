"""Private loopback TCP relay with an explicit outage marker (test fixture only).

Run with an existing disposable Mattermost port bound to loopback. The relay
never binds or dials an external address or logs traffic. Creating the
marker closes current connections and rejects new ones; removing it lets
the client reconnect. The optional history-fault mode reads only the HTTP
request target and Connection header (no credential or body inspection)
to inject deterministic failures before the production request reaches the
disposable server.
"""
import argparse
import asyncio
import contextlib
import json
import pathlib
import uuid


class PostAttempts:
    def __init__(self):
        self.run_id = uuid.uuid4().hex
        self.count = 0
        self.complete = True

    def inspect(self, first_line):
        fields = first_line.split(b" ")
        if len(fields) != 3 or not fields[1].startswith(b"/") or fields[2] not in (b"HTTP/1.0", b"HTTP/1.1"):
            self.complete = False
            raise ValueError("Invalid fixture request line")
        method, target, _ = fields
        path = target.partition(b"?")[0]
        if method == b"POST" and path == b"/api/v4/posts":
            self.count += 1
        return method == b"GET" and path == b"/__postroom_fixture/post-attempts"

    def reply(self, *, pending_headers=False):
        body = json.dumps({"runID": self.run_id, "attempts": self.count,
                           "complete": self.complete and not pending_headers}).encode("ascii")
        return (b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                b"Cache-Control: no-store\r\nConnection: close\r\nContent-Length: "
                + str(len(body)).encode("ascii") + b"\r\n\r\n" + body)


async def run(upstream, port_file, marker, history_faults=False, hold_history=None, post_attempts=None):
    connections = set()
    unclassified = set()
    older_requests = 0
    observed = marker.with_suffix(".observed")

    async def pipe(source, target):
        while chunk := await source.read(65536):
            target.write(chunk)
            await target.drain()

    async def relay(source, client):
        nonlocal older_requests
        active = asyncio.current_task()
        connections.add(active)
        upstream_writer = None
        pipes = []
        try:
            if marker.exists():
                if post_attempts is not None:
                    post_attempts.complete = False
                return
            inspect_headers = history_faults or hold_history is not None or post_attempts is not None
            if inspect_headers:
                try:
                    headers = await asyncio.wait_for(source.readuntil(b"\r\n\r\n"), timeout=10)
                except asyncio.IncompleteReadError as error:
                    if post_attempts is not None and error.partial:
                        post_attempts.complete = False
                    return
                except (asyncio.TimeoutError, asyncio.LimitOverrunError, OSError):
                    if post_attempts is not None:
                        post_attempts.complete = False
                    return
                first = headers.split(b"\r\n", 1)[0]
                if post_attempts is not None:
                    snapshot = post_attempts.inspect(first)
                    unclassified.remove(client)
                    if snapshot:
                        client.write(post_attempts.reply(pending_headers=bool(unclassified)))
                        await client.drain()
                        return
                history = first.startswith(b"GET /api/v4/channels/") and b"/posts?" in first
                if history and hold_history is not None and hold_history.exists():
                    hold_history.with_suffix(".history-observed").touch()
                    while hold_history.exists():
                        await asyncio.sleep(0.05)
                if history_faults and history and b"before=" in first:
                    older_requests += 1
                    if older_requests == 1:
                        client.write(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        await client.drain()
                        return
                    if older_requests == 2:
                        port_file.with_suffix(".history-delay").touch()
                        await asyncio.sleep(1.4)
                if b"upgrade: websocket" not in headers.lower():
                    fields = [line for line in headers.split(b"\r\n")[:-2]
                              if not line.lower().startswith(b"connection:")]
                    headers = b"\r\n".join(fields + [b"Connection: close", b"", b""])
            target, upstream_writer = await asyncio.open_connection("127.0.0.1", upstream)
            if inspect_headers:
                upstream_writer.write(headers)
                await upstream_writer.drain()
            pipes = [
                asyncio.create_task(pipe(source, upstream_writer)),
                asyncio.create_task(pipe(target, client)),
            ]
            await asyncio.wait(pipes, return_when=asyncio.FIRST_COMPLETED)
        except (OSError, asyncio.CancelledError, ValueError):
            pass
        finally:
            unclassified.discard(client)
            for task in pipes:
                task.cancel()
            for writer in (client, upstream_writer):
                if writer is not None:
                    writer.close()
            await asyncio.gather(*pipes, return_exceptions=True)
            connections.discard(active)

    def accept(source, client):
        # Register in the accept callback, before the relay task can be scheduled.
        if post_attempts is not None:
            unclassified.add(client)
        asyncio.create_task(relay(source, client))

    async with await asyncio.start_server(accept, "127.0.0.1", 0) as server:
        port_file.write_text(str(server.sockets[0].getsockname()[1]))
        try:
            while True:
                if marker.exists():
                    if post_attempts is not None:
                        post_attempts.complete = False
                    pending = list(connections)
                    for task in pending:
                        task.cancel()
                    await asyncio.gather(*pending, return_exceptions=True)
                    if not observed.exists():
                        observed.touch()
                elif observed.exists():
                    observed.unlink()
                await asyncio.sleep(0.05)
        finally:
            with contextlib.suppress(FileNotFoundError):
                observed.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("upstream_port", type=int)
    parser.add_argument("ready_path", type=pathlib.Path)
    parser.add_argument("outage_path", type=pathlib.Path)
    parser.add_argument("--history-fail-and-delay", action="store_true",
                        help="Fail the first before request and delay the second in the disposable fixture.")
    parser.add_argument("--hold-history", type=pathlib.Path,
                        help="Hold channel history requests while this marker exists.")
    parser.add_argument("--count-post-attempts", action="store_true",
                        help="Count message POST attempts for one isolated HTTP loopback client.")
    args = parser.parse_args()
    if not 1024 <= args.upstream_port <= 65535:
        parser.error("Expected a nonprivileged disposable Mattermost loopback port.")
    if args.count_post_attempts and (args.history_fail_and_delay or args.hold_history is not None):
        parser.error("Use a fresh relay without fault injection when counting POST attempts.")
    asyncio.run(run(args.upstream_port, args.ready_path, args.outage_path, args.history_fail_and_delay,
                    args.hold_history, PostAttempts() if args.count_post_attempts else None))


if __name__ == "__main__":
    main()
