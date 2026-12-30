"""Disposable, loopback-only MFA simulator ahead of a synthetic Mattermost fixture.

Only password login is simulated: no code requests TOTP, a wrong test code
returns the pinned API's error, and the successful synthetic code is forwarded
to the fixture's ordinary password validation. All other traffic, including
WebSocket upgrades, goes directly to the fixture. Never logs request data.
"""
import argparse
import asyncio
import json
import pathlib


async def relay(reader, writer, upstream):
    upstream_writer = None
    tasks = []
    try:
        request = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), timeout=10)
        if request.startswith(b"POST /api/v4/users/login HTTP/1.1\r\n"):
            headers = request.decode("ascii").split("\r\n")
            length = next((int(line.split(":", 1)[1]) for line in headers[1:]
                           if line.lower().startswith("content-length:")), 0)
            if not 0 < length <= 4096:
                return
            payload = await asyncio.wait_for(reader.readexactly(length), timeout=10)
            fields = json.loads(payload)
            code = fields.get("token")
            if code != "012345":
                error = ("mfa.validate_token.authenticate.app_error" if code is None
                         else "api.user.check_user_mfa.bad_code.app_error")
                message = json.dumps({"id": error}).encode("ascii")
                writer.write(b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n"
                             b"Content-Type: application/json\r\nContent-Length: " +
                             str(len(message)).encode("ascii") + b"\r\n\r\n" + message)
                await writer.drain()
                return
            fields.pop("token", None)
            payload = json.dumps(fields).encode()
            headers = [line for line in headers if not line.lower().startswith("content-length:")]
            headers.insert(1, f"Content-Length: {len(payload)}")
            request = "\r\n".join(headers).encode("ascii") + payload
        target, upstream_writer = await asyncio.open_connection("127.0.0.1", upstream)
        upstream_writer.write(request)
        await upstream_writer.drain()

        async def pipe(source, sink):
            while content := await source.read(65536):
                sink.write(content)
                await sink.drain()

        tasks = [asyncio.create_task(pipe(reader, upstream_writer)), asyncio.create_task(pipe(target, writer))]
        await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
    except (OSError, EOFError, ValueError, asyncio.TimeoutError, asyncio.LimitOverrunError):
        pass
    finally:
        for task in tasks:
            task.cancel()
        writer.close()
        if upstream_writer is not None:
            upstream_writer.close()
        await asyncio.gather(*tasks, return_exceptions=True)


async def run(port, ready):
    async with await asyncio.start_server(
        lambda reader, writer: relay(reader, writer, port), "127.0.0.1", 0
    ) as local:
        ready.write_text(str(local.sockets[0].getsockname()[1]))
        await local.serve_forever()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("upstream_port", type=int)
    parser.add_argument("ready_file", type=pathlib.Path)
    args = parser.parse_args()
    if not 1024 <= args.upstream_port <= 65535:
        parser.error("Expected a nonprivileged disposable fixture port.")
    asyncio.run(run(args.upstream_port, args.ready_file))
