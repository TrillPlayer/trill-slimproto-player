#!/usr/bin/env python3
"""Cut both TCP connections to a native player and verify continuous playout."""

import asyncio
from pathlib import Path
import re
import subprocess
import tempfile
import time

from trill import CLIENT, RUST, SERVER, rpc, spare_ports, stop


async def wait_for(description, probe, seconds=18):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            result = await asyncio.to_thread(probe)
            if result:
                return result
        except OSError:
            pass
        await asyncio.sleep(0.1)
    raise AssertionError(description)


class Relay:
    def __init__(self):
        self.available = True
        self.sockets = set()
        self.offsets = []

    def disconnect(self):
        self.available = False
        for socket in self.sockets:
            socket.transport.abort()

    async def serve(self, port, control):
        async def connection(reader, writer):
            upstream = None
            try:
                if not self.available:
                    return
                source, upstream = await asyncio.open_connection("127.0.0.1", port)
                self.sockets.update((writer, upstream))

                async def copy(src, dest, request=False):
                    if request and not control:
                        header = await src.readuntil(b"\r\n\r\n")
                        if match := re.search(rb"&offset=(\d+) ", header):
                            self.offsets.append(int(match[1]))
                        dest.write(header)
                        await dest.drain()
                    while chunk := await src.read(32768):
                        if control:
                            await asyncio.sleep(0.08)
                        elif not request:
                            # Keep the media socket active until the handoff.
                            await asyncio.sleep(len(chunk) / 400_000)
                        dest.write(chunk)
                        await dest.drain()

                tasks = [asyncio.create_task(copy(reader, upstream, True)),
                         asyncio.create_task(copy(source, writer))]
                _, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                for task in pending:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
            finally:
                for socket in filter(None, (writer, upstream)):
                    self.sockets.discard(socket)
                    socket.close()

        return await asyncio.start_server(connection, "127.0.0.2", port)


async def handoff(extension):
    with tempfile.TemporaryDirectory(prefix="trill-roaming-") as temp:
        root = Path(temp)
        music = root / "music"
        music.mkdir()
        # A FLAC sine can fit entirely in socket buffers before the outage.
        # Seeded noise keeps the direct FLAC and decoded PCM transfers active.
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "anoisesrc=sample_rate=44100:seed=523",
                        "-sample_fmt", "s16", "-t", "120", "-metadata", "title=Roaming test",
                        str(music / f"test.{extension}")], check=True)
        config = root / "trill.toml"
        config.write_text("[cast]\nenabled = false\n[lyrics]\nfetch = false\n")
        port, cli, slim = spare_ports()
        network = Relay()
        async with await network.serve(port, False), await network.serve(slim, True):
            status = lambda: rpc(port, RUST, "status", "-", 1)

            def player():
                players = rpc(port, "", "players", 0, 10).get("players_loop", [])
                return next((p for p in players if p["playerid"] == RUST), {})

            with (root / "server.log").open("w") as server_log, (root / "player.log").open("w") as client_log:
                server = subprocess.Popen(
                    [SERVER, "--config", config, "--bind", "127.0.0.1", "--http-port", str(port),
                     "--cli-port", str(cli), "--slimproto-port", str(slim), "--music", music,
                     "--data-dir", root / "data"], stdout=server_log, stderr=server_log)
                client = None
                try:
                    titles = await wait_for("Trill scanned the test track", lambda: rpc(port, "", "titles", 0, 5).get("titles_loop"))
                    client = subprocess.Popen([CLIENT, f"127.0.0.2:{slim}", RUST, "Roaming player", "--clock"],
                                              stdout=client_log, stderr=client_log)
                    await wait_for("player connected", player)
                    rpc(port, RUST, "playlistcontrol", "cmd:load", f"track_id:{titles[0]['id']}")
                    await wait_for("adaptive reserve", lambda: (player().get("network", {}).get("buffered_ms") or 0) >= 12_000)
                    await wait_for("initial playback", lambda: status()["time"] > 1)
                    before = status()["time"]
                    started = time.monotonic()
                    network.disconnect()
                    await asyncio.sleep(5)
                    network.available = True
                    await wait_for("control reconnected", player)
                    await wait_for("HTTP resumed at a byte offset", lambda: network.offsets)
                    after = await wait_for("position updated", lambda: status()["time"] if status()["time"] > before + 4 else None)
                    assert abs(after - before - (time.monotonic() - started)) < 1.6, (before, after)
                    assert status()["mode"] == "play" and status()["playlist_cur_index"] == "0", status()
                    assert network.offsets[-1] > 0, network.offsets
                    if extension == "wav":  # Mono 16-bit PCM resumes at a frame boundary.
                        assert network.offsets[-1] % 2 == 0, network.offsets
                except Exception:
                    print((root / "server.log").read_text()[-5000:])
                    print((root / "player.log").read_text()[-5000:])
                    raise
                finally:
                    if client is not None:
                        stop(client)
                    stop(server)
    print(f"PASS: {extension} playback resumed after a five-second TCP outage")


async def main():
    for extension in ("wav", "flac"):
        await handoff(extension)


if __name__ == "__main__":
    asyncio.run(main())
