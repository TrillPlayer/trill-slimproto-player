#!/usr/bin/env python3
"""Measure how long a volume change takes to be heard through PulseAudio.

Starts its own PulseAudio with a null sink that takes 0.9 s at a time, like a
Raspberry Pi I2S card, so run it in a container with pulseaudio, pulseaudio-utils
and Python, as a user other than root:

    docker run --rm --init --network none -u 1000 -e HOME=/tmp \\
        -v "$PWD/tests:/tests:ro" -v "$PLAYER:/player:ro" --entrypoint python3 \\
        IMAGE /tests/volume_latency.py /player

The stream's left/right ratio is its position and its level is the volume, so a
recording of the sink shows which frame each change reached.
"""
import array
import os
import socket
import statistics
import struct
import subprocess
import sys
import tempfile
import threading
import time

RATE, SECONDS, FULL = 44100, 32, 1 << 30
FRAMES = RATE * SECONDS
LIMIT_MS = 300


def main(player):
    runtime = tempfile.mkdtemp()
    os.environ["XDG_RUNTIME_DIR"] = runtime
    audio = array.array("i", (v for n in range(FRAMES) for v in (FULL // FRAMES * n, FULL))).tobytes()
    subprocess.Popen(["pulseaudio", "-n", "--daemonize=no", "--exit-idle-time=-1", "--log-level=error", "--disable-shm=yes",
                      "-L", "module-native-protocol-unix",
                      "-L", f"module-null-sink sink_name=test format=s32le rate={RATE}"], stderr=subprocess.DEVNULL)
    time.sleep(1.5)
    recording = os.path.join(runtime, "recording")
    with open(recording, "wb") as file:
        subprocess.Popen(["parec", "-d", "test.monitor", "--raw", "--format=s32le", f"--rate={RATE}", "--channels=2",
                          "--latency-msec=900"], stdout=file)
    web, control = (socket.create_server(("127.0.0.1", 0)) for _ in range(2))

    def media():
        connection, _ = web.accept()
        connection.recv(4096)
        try:
            connection.sendall(b"HTTP/1.0 200 OK\r\n\r\n" + audio)
            connection.shutdown(socket.SHUT_WR)
        except OSError:
            pass

    threading.Thread(target=media, daemon=True).start()
    subprocess.Popen([player, f"127.0.0.1:{control.getsockname()[1]}", "02:18:92:00:00:03", "Volume test", "--pulse", "test"])
    control.settimeout(10)
    link, _ = control.accept()
    link.settimeout(None)
    link.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    lock, reports, changes = threading.Lock(), [], []

    def send(command, body):
        with lock:
            link.sendall(struct.pack(">H", len(body) + 4) + command + body)

    def read():
        stream = link.makefile("rb")
        while header := stream.read(8):
            body = stream.read(int.from_bytes(header[4:]))
            if header[:4] == b"NSYN":
                reports.append((time.monotonic() * 1000, struct.unpack(">3I", body[:12])))

    def volume(gain):
        fixed = int(gain * 65536)
        changes.append((time.monotonic() * 1000, fixed / 65536))
        send(b"audg", struct.pack(">IIBBII", 0, 0, 1, 255, fixed, fixed))

    def strm(op, param=0, request=b""):
        send(b"strm", op + b"1p3321" + bytes([10, 0, 0, ord("0"), 0, 0, 0])
             + struct.pack(">IHI", param, web.getsockname()[1], 0) + request)

    threading.Thread(target=read, daemon=True).start()
    time.sleep(0.3)
    send(b"nset", struct.pack(">HBH", 0, 1, 0))
    volume(1.0)
    send(b"aude", b"\1\1")
    strm(b"s", 0, b"GET /stream?player=x&seq=5 HTTP/1.0\r\n\r\n")
    start = time.monotonic()
    plan = [(8, 0.5), (12, 0.25), *((16 + i * 0.08, 0.1 + 0.02 * (i * 7 % 40)) for i in range(40)), (19.2, 0.7), (24, 0.4)]
    for tick in range(28 * 20):
        while plan and plan[0][0] <= tick / 20:
            volume(plan.pop(0)[1])
        strm(b"t", tick + 1)
        time.sleep(max(0, start + (tick + 1) / 20 - time.monotonic()))

    # Position against the player's own clock, and against ours.
    settled = [(at, position, position - clock) for at, (_, clock, position) in reports if position > 4000]
    steady = statistics.median(error for *_, error in settled)
    stray = max(abs(error - steady) for *_, error in settled)
    offset = statistics.median(position - at for at, position, _ in settled)
    print(f"position strayed {stray:.0f} ms at most through {len(changes) - 1} changes")

    heard = array.array("i")
    with open(recording, "rb") as file:
        data = file.read()
    heard.frombytes(data[:len(data) // 8 * 8])
    levels = array.array("f", [-1]) * FRAMES
    for left, right in zip(heard[::2], heard[1::2]):
        if right > FULL // 1000:
            frame = round(left / right * FRAMES)
            if 0 <= frame < FRAMES:
                levels[frame] = right / FULL
    late = False
    for index in (1, 2, -2, -1):
        at, gain = changes[index]
        asked = int((at + offset) * RATE / 1000)
        run = 0
        for frame in range(asked - RATE // 10, min(FRAMES, asked + 5 * RATE)):
            run = run + 1 if abs(levels[frame] - gain) < 0.002 else 0
            if run == 1000:
                break
        delay = (frame - 999 - asked) / RATE * 1000 if run == 1000 else float("inf")
        late |= delay > LIMIT_MS
        print(f"volume {gain:.2f} heard after {delay:.0f} ms")
    if late or stray > 20:
        sys.exit("FAIL")
    print("PASS")


if __name__ == "__main__":
    main(sys.argv[1])
