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
import pathlib


async def run(upstream, port_file, marker, history_faults=False, hold_history=None):
    connections = set()
    older_requests = 0
    observed = marker.with_suffix(".observed")

    async def pipe(source, target):
        while chunk := await source.read(65536):
            target.write(chunk)
            await target.drain()

    async def relay(source, client):
        nonlocal older_requests
        if marker.exists():
            client.close()
            return
        active = asyncio.current_task()
        connections.add(active)
        upstream_writer = None
        pipes = []
        try:
            if history_faults or hold_history is not None:
                headers = await asyncio.wait_for(source.readuntil(b"\r\n\r\n"), timeout=10)
                first = headers.split(b"\r\n", 1)[0]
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
            if history_faults or hold_history is not None:
                upstream_writer.write(headers)
                await upstream_writer.drain()
            pipes = [
                asyncio.create_task(pipe(source, upstream_writer)),
                asyncio.create_task(pipe(target, client)),
            ]
            await asyncio.wait(pipes, return_when=asyncio.FIRST_COMPLETED)
        except (OSError, asyncio.CancelledError, asyncio.TimeoutError, asyncio.IncompleteReadError, asyncio.LimitOverrunError):
            pass
        finally:
            for task in pipes:
                task.cancel()
            for writer in (client, upstream_writer):
                if writer is not None:
                    writer.close()
            await asyncio.gather(*pipes, return_exceptions=True)
            connections.discard(active)

    async with await asyncio.start_server(relay, "127.0.0.1", 0) as server:
        port_file.write_text(str(server.sockets[0].getsockname()[1]))
        try:
            while True:
                if marker.exists():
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
    args = parser.parse_args()
    if not 1024 <= args.upstream_port <= 65535:
        parser.error("Expected a nonprivileged disposable Mattermost loopback port.")
    asyncio.run(run(args.upstream_port, args.ready_path, args.outage_path, args.history_fail_and_delay,
                    args.hold_history))


if __name__ == "__main__":
    main()
