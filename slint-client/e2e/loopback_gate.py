"""Private loopback TCP relay with an explicit outage marker (test fixture only).

Run with an existing disposable Mattermost port bound to loopback. The relay
does not inspect or log credentials or data and will never bind or dial an
external address. Creating the marker closes all current connections and
rejects new ones; removing it reconnects subsequent client attempts.
"""
import argparse
import asyncio
import contextlib
import pathlib


async def run(upstream, port_file, marker):
    connections = set()
    observed = marker.with_suffix(".observed")

    async def pipe(source, target):
        while chunk := await source.read(65536):
            target.write(chunk)
            await target.drain()

    async def relay(source, client):
        if marker.exists():
            client.close()
            return
        active = asyncio.current_task()
        connections.add(active)
        upstream_writer = None
        pipes = []
        try:
            target, upstream_writer = await asyncio.open_connection("127.0.0.1", upstream)
            pipes = [
                asyncio.create_task(pipe(source, upstream_writer)),
                asyncio.create_task(pipe(target, client)),
            ]
            await asyncio.wait(pipes, return_when=asyncio.FIRST_COMPLETED)
        except (OSError, asyncio.CancelledError):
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
    args = parser.parse_args()
    if not 1024 <= args.upstream_port <= 65535:
        parser.error("Expected a nonprivileged disposable Mattermost loopback port.")
    asyncio.run(run(args.upstream_port, args.ready_path, args.outage_path))


if __name__ == "__main__":
    main()
