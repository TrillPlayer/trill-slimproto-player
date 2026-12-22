# Trill SlimProto Player

The shared Rust engine in `src/*.rs` is [LGPL-2.1-only](LICENSE). The Linux frontend in `src/bin/`, tools and examples are [Apache-2.0](LICENSE-APACHE). Symphonia is MPL-2.0. The Android wrapper lives in the Trill checkout.

The first milestone covers server-decoded PCM, up to 48 kHz, using SlimProto control messages and an HTTP media connection to the paired server. It accepts signed 16-bit, packed 24-bit, and 32-bit mono or stereo streams. The engine buffers audio on a separate worker, stages the next track, reports playback at the device cursor, and applies scheduled starts and pause/skip corrections. Each output backend supplies a nonblocking write and a count of frames still queued for presentation. The implementation uses the public packet descriptions and Trill interoperability tests. [SlimProto reference](https://lyrion.org/reference/slimproto-protocol/)

## Build and test

Run these commands from the repository root. The default Linux build links against the system libpulse development library (`libpulse-dev` on Debian and Ubuntu). It plays through PulseAudio or [PipeWire's PulseAudio service](https://docs.pipewire.org/page_man_pipewire-pulse_1.html). Start it as the desktop user so it can reach that user's audio service.

A timed pause (`strm p` with an interval) puts silence into the stream after the audio already queued, and a skip is measured from what is being heard. Both take the length of the queue to be heard. Until then `NSYN` reports carry flag 4, and further corrections are ignored.

The PulseAudio output asks the audio service to hold two seconds (it may grant less) and starts after one. Positions come from the service's own timing reports, carried forward at the device's rate; libpulse's interpolation is far out for many seconds after a start on cards that take a second of audio at a time. Shared services such as Home Assistant OS's can't keep a shorter request topped up. Pause corks the stream, so it still stops at once. The player prints the buffer it was granted, and every 10 seconds the number of times playback ran dry, if any.

Volume changes, mute and Trill's fades set the volume of the player's own PulseAudio stream, so they are heard ahead of the queued audio, as far as the sound card lets the service rewrite its buffer. Replay gain stays in the samples and changes exactly with the track. The stream's volume in a desktop mixer (or Home Assistant's audio service) follows Trill's, and a level set there lasts until Trill next changes the volume. The sink's own volume is left alone; on a service using flat volumes, where a stream's volume moves the sink's, the player scales the samples instead and changes wait for the queue. Direct ALSA output also scales the samples, with a queue of tens of milliseconds. Other backends can apply the volume by implementing `Output::volume`.

```sh
cargo test --locked
cargo build --release --locked
target/release/slimproto-player 192.168.50.10
```

You can run the executable from any directory. Start it with a server hostname or IP address. The port defaults to 3483. Choose the player in Trill to control playback and grouping, and press Ctrl+C in the terminal to exit.

The player defaults to the system hostname and a network interface MAC, preferring physical interfaces with permanent addresses. Use `-m MAC` or `--mac MAC` to supply a specific identity, and `-n NAME` or `--name NAME` to set the name. You can also pass the server as `-s SERVER`. The earlier positional form `SERVER MAC NAME` still works.

```sh
target/release/slimproto-player -s 192.168.50.10 -m 02:18:92:00:00:10 -n "Office"
```

The Linux binary can be built on x86-64 or ARM64 using the same commands. The prebuilt binaries use glibc 2.34 or newer and link to the system libpulse and libasound runtime libraries.

The desktop's default output is used unless you pass `--pulse SINK`. Find sink names with `pactl list short sinks`. For direct ALSA output, install the system ALSA development library, add `--features alsa` to the build command, and pass `--alsa default` to the player. Use `--no-default-features` on builds that should omit libpulse. The executable also offers `--clock` for automated tests.

Use a distinct locally administered MAC for each player if you run multiple players on one host. To keep an existing pairing, pass its MAC with `-m`. If Trill requires approval for new players, approve the new player in Trill and reconnect.

The isolated integration test needs a built Trill server, FFmpeg, and Squeezelite. It plays, pauses, resumes, seeks, advances to the next track, then joins a group with Squeezelite and reads the server's measured drift. It uses software clocks by default. Pass `--pulse SINK` to exercise the Rust player's desktop output against a test sink. Hardware tests are required to measure audible sync.

```sh
cargo build --release --locked --offline -j 8
python3 tests/trill.py
```

`tests/volume_latency.py` measures how long a volume change takes to be heard through PulseAudio, and how steady the position stays meanwhile. It brings its own PulseAudio and server, and runs in a container; see the top of the file.

## Codecs

The player receives PCM. Trill can generate it from FLAC, MP3, AAC, ALAC, Ogg Vorbis, WAV and AIFF. A Trill server with FFmpeg can also decode formats such as Opus and WavPack. Trill can resample sources above 48 kHz for this client. The Linux audio service receives PCM in all cases.

Direct compressed playback can start with FLAC, MP3, Vorbis and AAC-LC. Trill already has paths to serve those formats to clients that advertise the corresponding decoders. [Symphonia](https://github.com/pdeljanov/Symphonia) offers a Rust decoder for each of them and for ALAC. Direct Opus is also possible through [libopusfile](https://opus-codec.org/docs/). The existing PCM path can handle formats and seeks that Trill cannot serve directly.

## Android

The standard Android APK uses this crate for home playback and AAudio frame timestamps to estimate presentation time. The Kotlin app handles media controls and offline playback. Build instructions are in the [Android README](../android/README.md#requirements).

Confirm output timing, route changes and long-running group playback on household Android hardware before release.

## Network playback

Trill's **Settings → Players → Network playback** controls the maximum adaptive
reserve for solo playback. The player starts with a few seconds of audio and
increases the target after poor throughput, high round-trip times or repeated
connection losses. It caps fetching ahead while retaining headroom above
playback speed. A stable connection gradually brings the target back down.

Finite streams can resume at their exact PCM offset over a new connection.
The player holds the current and upcoming tracks in memory, so coverage is
limited to the audio already received. Groups, live radio, and players with
parental rules or timers use the normal short buffer. A server restart resets
the playback session independently of the controller's selected player.

`python3 tests/roaming.py` simulates a high-latency link
and a five-second interruption of both TCP connections.
