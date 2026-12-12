#!/usr/bin/env python3
"""Exercise the PCM client against an isolated Trill and a clocked Squeezelite."""
import argparse
import contextlib
import http.client
import json
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import time

CRATE = Path(__file__).resolve().parents[1]
SERVER = CRATE.parent / "target/release/trill"
CLIENT = CRATE / "target/debug/slimproto-player"
RUST = "02:18:92:00:00:01"
REFERENCE = "02:18:92:00:00:02"
PACER = """
import sys, time
deadline = time.monotonic()
while audio := sys.stdin.buffer.read(1764):
    deadline = max(deadline, time.monotonic() - .04) + len(audio) / 176400
    time.sleep(max(0, deadline - time.monotonic()))
"""


def spare_ports():
    with contextlib.ExitStack() as stack:
        listeners = [stack.enter_context(socket.socket()) for _ in range(3)]
        for listener in listeners:
            listener.bind(("127.0.0.1", 0))
        return [listener.getsockname()[1] for listener in listeners]


def until(description, predicate, seconds=10):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            value = predicate()
            if value:
                return value
        except OSError:
            pass
        time.sleep(0.1)
    raise AssertionError(description)


def rpc(port, player, *command):
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=3)
    try:
        body = json.dumps({"id": 1, "method": "slim.request", "params": [player, command]})
        connection.request("POST", "/jsonrpc.js", body)
        reply = json.load(connection.getresponse())
        assert not reply.get("error"), reply
        return reply["result"]
    finally:
        connection.close()


def stop(process):
    if process.poll() is None:
        process.terminate()
        process.wait(timeout=5)


def verify(port, log):
    def request(player, *command):
        return rpc(port, player, *command)

    def status(player=RUST):
        return request(player, "status", "-", 1)

    until("both players connected", lambda: request("", "serverstatus", 0, 10)["player count"] == 2)
    albums = until("album scanned", lambda: request("", "albums", 0, 20).get("albums_loop"))
    album = f"album_id:{albums[0]['id']}"
    request(RUST, "playlistcontrol", "cmd:load", album)
    until("standalone PCM playback", lambda: status().get("time", 0) > 0.6)
    request(RUST, "pause", 1)
    time.sleep(0.4)
    paused = status()["time"]
    time.sleep(0.4)
    assert abs(status()["time"] - paused) < 0.08, status()
    request(RUST, "pause", 0)
    until("resume", lambda: status()["time"] > paused + 0.3)
    request(RUST, "time", 19)
    until("seek and next track", lambda: status().get("playlist_cur_index") == "1", 5)
    request(RUST, "sync", REFERENCE)
    request(REFERENCE, "playlistcontrol", "cmd:load", album)
    until("group playing", lambda: status().get("sync_master") == REFERENCE and status().get("mode") == "play")
    until("both outputs reported the scheduled start", lambda: all(
        re.search(fr"{player} STMs elapsed=", log.read_text()) for player in (RUST, REFERENCE)
    ))

    def measured_drift():
        return [int(value) for value in re.findall(fr"{RUST}: drift (-?\d+) ms vs {REFERENCE}", log.read_text())]

    drift = until("group settled within 30 ms in Trill's feedback loop",
                  lambda: (samples if len(samples := measured_drift()) >= 5
                           and max(map(abs, samples[-3:])) <= 30 else None), 16)
    assert "synced start of 2 players" in log.read_text()
    print(f"PASS: PCM playback, pause/resume, seek, track advance and mixed sync (last readings {drift[-3:]} ms)")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pulse", metavar="SINK", help="use a PulseAudio test sink in place of the software clock")
    options = parser.parse_args()
    output = ["--pulse", options.pulse] if options.pulse else ["--clock"]
    with tempfile.TemporaryDirectory(prefix="trill-rust-player-") as temp, contextlib.ExitStack() as stack:
        root = Path(temp)
        album = root / "music" / "Player test"
        album.mkdir(parents=True)
        for index, frequency in enumerate((330, 440, 550), start=1):
            subprocess.run([
                "ffmpeg", "-v", "error", "-f", "lavfi", "-i", f"sine=frequency={frequency}:sample_rate=44100",
                "-t", "20", "-metadata", f"title=Tone {index}", "-metadata", "artist=Test",
                "-metadata", "album=Player test", "-metadata", f"track={index}", str(album / f"{index}.flac"),
            ], check=True)
        config = root / "trill.toml"
        config.write_text("[cast]\nenabled = false\n")
        port, cli, slim = spare_ports()
        logs = [root / filename for filename in ("server.log", "rust.log", "reference.log")]

        def launch(args, path, **options):
            logfile = stack.enter_context(path.open("a"))
            process = subprocess.Popen(args, stdout=logfile, stderr=logfile, **options)
            stack.callback(stop, process)
            return process

        launch([SERVER, "--config", config, "--bind", "127.0.0.1", "--http-port", str(port),
                "--cli-port", str(cli), "--slimproto-port", str(slim), "--music", album.parent,
                "--data-dir", root / "data", "--log", "trill=trace"], logs[0])
        until("server listening", lambda: rpc(port, "", "serverstatus", 0, 0))
        endpoint = f"127.0.0.1:{slim}"
        launch([CLIENT, endpoint, RUST, "Rust player", *output], logs[1])
        with logs[2].open("w") as reference_log:
            reference = subprocess.Popen(["squeezelite", "-s", endpoint, "-n", "Reference", "-m", REFERENCE,
                                          "-o", "-", "-a", "16", "-r", "44100-44100"],
                                         stdout=subprocess.PIPE, stderr=reference_log)
        stack.callback(stop, reference)
        launch([sys.executable, "-c", PACER], logs[2], stdin=reference.stdout)
        reference.stdout.close()
        try:
            verify(port, logs[0])
        except Exception:
            for path in logs:
                print(path.name, path.read_text()[-7000:], file=sys.stderr)
            raise


if __name__ == "__main__":
    main()
