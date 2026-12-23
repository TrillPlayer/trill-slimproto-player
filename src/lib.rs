// SPDX-License-Identifier: LGPL-2.1-only
//! A SlimProto PCM player with an injectable audio output and clock.
//!
//! The device backend accepts interleaved signed 32-bit PCM. Reporting the
//! number of frames still queued lets the engine measure playback at the
//! output rather than at the network reader or write cursor.

mod control;
mod decode;
mod local;
mod network;
mod rate;
mod stream;
mod wire;

pub use local::{LocalFile, set_files as set_local_files};
pub use network::Route;
pub use wire::Format;

use std::collections::VecDeque;
use std::io;
use std::hash::{BuildHasher, RandomState};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use control::Link;
use network::Adaptive;
use stream::{Part, Stream};
use wire::{Start, fixed};

pub trait Output {
    /// Open or reset the device for the format's sample rate and channels. The
    /// input to `write` is always native-endian i32, regardless of wire width.
    fn configure(&mut self, format: Format) -> io::Result<()>;
    /// Submit some whole frames without waiting for the device to play them.
    fn write(&mut self, samples: &[i32]) -> io::Result<usize>;
    /// Count submitted frames that have yet to reach the device's output.
    fn queued_frames(&mut self) -> io::Result<usize>;
    /// Number of frames the device can accept on this iteration. Backends
    /// without a writable-size query use a short window of queued audio.
    fn writable_frames(&mut self, format: Format, queued: usize) -> io::Result<usize> {
        Ok(((format.rate / 40) as usize).saturating_sub(queued))
    }
    /// Everything there is to play has been written. A backend that gathers
    /// audio before it starts must now play what it has, however short.
    /// Called repeatedly until the queue is empty or more audio comes.
    fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Discard queued sound and return the device to an empty state.
    fn clear(&mut self) -> io::Result<()>;
    /// Hold or release queued sound. Backends with a long queue implement
    /// this so a pause is immediate. The engine releases it before writing.
    fn pause(&mut self, _paused: bool) -> io::Result<()> {
        Ok(())
    }
    /// The player was switched on or off in Trill. Told once when the server
    /// first says which, then on each change, for a host that switches an
    /// amplifier with the player.
    fn power(&mut self, _on: bool) {}
    /// Set the listening volume at the device, as linear left and right gains,
    /// so that a change is heard ahead of the queued sound. Called on each
    /// change, whether or not a format is configured; the backend keeps the
    /// volume for streams it opens later. A backend with a short queue leaves
    /// this returning false, and the engine scales the samples instead. The
    /// answer must stay the same for the life of the output.
    fn volume(&mut self, _gain: [f64; 2]) -> io::Result<bool> {
        Ok(false)
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub server: SocketAddr,
    pub address: [u8; 6],
    pub name: String,
    /// The operating system owns the listening volume on this device.
    pub local_volume: bool,
    /// The server sets the volume, but the host application applies it (to a
    /// TV's or amplifier's own volume), so the samples stay at full level.
    pub host_volume: bool,
}

/// Run the player on a fixed server address, including reconnection to Trill.
pub fn play(config: &Config, output: &mut impl Output, stop: &AtomicBool) -> io::Result<()> {
    play_on_route(config, output, stop, &Route::new(config.server))
}

/// Run the player while the host application updates the active network route.
pub fn play_on_route(config: &Config, output: &mut impl Output, stop: &AtomicBool, route: &Route) -> io::Result<()> {
    if config.name.is_empty() || config.name.len() > 63 || config.name.chars().any(char::is_control)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "player name must be 1–63 bytes without control characters",
        ));
    }
    let session = RandomState::new().hash_one(config.address);
    let mut link = Link::open(route, config, session)?;
    let mut engine = Engine::new(output, route.clone());
    let result = engine.run(&mut link, config, stop, session);
    let cleared = engine.output.clear();
    result.and(cleared)
}

struct Track {
    id: u64,
    input: Stream,
    format: Format,
    samples: PcmBuffer,
    threshold: usize,
    /// For compressed audio: the start threshold in time, set in frames once
    /// the decoder knows the sample rate.
    threshold_ms: u32,
    compressed: bool,
    /// Frames decoded so far, to work out compressed audio's bitrate.
    decoded: u64,
    received: u64,
    cursor: u64,
    rendered: u64,
    step: u64,
    sync: bool,
    sync_skip_ms: u32,
    opened: bool,
    ended: bool,
    ready_announced: bool,
    next_announced: bool,
    gain: f64,
    generation: Option<u32>,
    failures: u32,
}

impl Track {
    fn open(id: u64, start: Start, route: Route) -> io::Result<Self> {
        let format = start.format;
        let threshold = start.threshold_frames;
        let mut threshold_ms = start.threshold_ms;
        let mut compressed = start.codec != wire::Codec::Pcm;
        let gain = start.gain;
        let generation = start.generation;
        let input = Stream::open(start, route)?;
        // A file of its own is decoded here, whatever Trill would have sent.
        if input.local {
            compressed = true;
            threshold_ms = threshold_ms.max(750);
        }
        Ok(Self {
            id,
            input,
            format,
            samples: PcmBuffer::default(),
            threshold,
            threshold_ms,
            compressed,
            decoded: 0,
            received: 0,
            cursor: 0,
            rendered: 0,
            step: rate::UNIT,
            sync: false,
            sync_skip_ms: 0,
            opened: false,
            ended: false,
            ready_announced: false,
            next_announced: false,
            gain,
            generation,
            failures: 0,
        })
    }

    fn channels(&self) -> usize {
        usize::from(self.format.channels)
    }

    fn frames(&self) -> usize {
        self.samples.len / self.channels()
    }

    fn ready(&self) -> bool {
        self.frames() >= self.threshold || (self.ended && self.frames() > 0)
    }

    /// The audio's rate on the wire, in kbit/s.
    fn wire_kbps(&self) -> u32 {
        let rate = u64::from(self.format.rate);
        if !self.compressed {
            return (rate * self.format.frame_bytes() as u64 * 8 / 1000) as u32;
        }
        // Until a second has been decoded, assume a high bitrate.
        if self.decoded < rate || rate == 0 {
            return 320;
        }
        (self.received * 8 * rate / self.decoded / 1000).clamp(32, 1500) as u32
    }

    fn buffered_ms(&self) -> u32 {
        (self.frames() as u64 * 1000 / u64::from(self.format.rate)) as u32
    }

    fn fill(&mut self, seconds: u16) -> io::Result<()> {
        let wire_capacity = wire::BUFFER_BYTES / self.format.frame_bytes();
        let adaptive = self.input.transfer.resumable.load(Ordering::Relaxed);
        let capacity = if adaptive { wire_capacity.max(seconds as usize * self.format.rate as usize) } else { wire_capacity };
        while self.frames() < capacity && !self.ended {
            match self.input.parts.try_recv() {
                Ok(Part::Open) => self.opened = true,
                Ok(Part::Format(format)) => {
                    self.format = format;
                    let wanted = format.rate as usize * self.threshold_ms as usize / 1000;
                    self.threshold = wanted.min(wire::BUFFER_BYTES / format.frame_bytes()).max(1);
                    break;
                }
                Ok(Part::Audio(samples, bytes)) => {
                    self.decoded += (samples.len() / self.channels()) as u64;
                    self.samples.push(samples);
                    self.received += bytes as u64;
                }
                Ok(Part::End) => self.ended = true,
                Ok(Part::Failed(error)) => return Err(error),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return Err(wire::invalid("PCM input ended without a result"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct PcmBuffer {
    chunks: VecDeque<Vec<i32>>,
    offset: usize,
    len: usize,
}

impl PcmBuffer {
    fn push(&mut self, samples: Vec<i32>) {
        self.len += samples.len();
        self.chunks.push_back(samples);
    }

    fn iter(&self) -> impl Iterator<Item = &i32> {
        self.chunks.iter().enumerate().flat_map(|(i, chunk)| {
            &chunk[if i == 0 { self.offset } else { 0 }..]
        })
    }

    fn discard(&mut self, mut count: usize) {
        self.len -= count;
        while count > 0 {
            let available = self.chunks.front().expect("buffered audio").len() - self.offset;
            if count < available {
                self.offset += count;
                break;
            }
            count -= available;
            self.chunks.pop_front();
            self.offset = 0;
        }
    }
}

#[derive(Clone, Copy)]
struct Span {
    track: u64,
    start: u64,
    end: u64,
    offset: u64,
    output_offset: u64,
    generation: Option<u32>,
    step: u64,
    rate: u32,
}

#[derive(Default)]
struct Timeline {
    spans: VecDeque<Span>,
    submitted: u64,
    presented: u64,
    track: Option<u64>,
    elapsed: u32,
    output_elapsed: u32,
    generation: Option<u32>,
}

impl Timeline {
    fn append(&mut self, track: &Track, frames: usize) {
        if frames == 0 {
            return;
        }
        let end = self.submitted + frames as u64;
        if let Some(last) = self.spans.back_mut()
            && last.track == track.id
            && last.end == self.submitted
            && last.step == track.step
            && last.offset + (last.end - last.start) * last.step == track.cursor
        {
            last.end = end;
        } else {
            self.spans.push_back(Span {
                track: track.id,
                start: self.submitted,
                end,
                offset: track.cursor,
                output_offset: track.rendered,
                generation: track.generation,
                step: track.step,
                rate: track.format.rate,
            });
        }
        self.submitted = end;
    }

    /// Record silence written between two parts of a track: the output moves
    /// on and the media position stands still.
    fn append_silence(&mut self, track: &Track, frames: usize) {
        if frames == 0 {
            return;
        }
        let end = self.submitted + frames as u64;
        self.spans.push_back(Span {
            track: track.id,
            start: self.submitted,
            end,
            offset: track.cursor,
            output_offset: track.rendered,
            generation: track.generation,
            step: 0,
            rate: track.format.rate,
        });
        self.submitted = end;
    }

    /// Return tracks that have just crossed the output cursor in order.
    fn present(&mut self, queued: usize) -> Vec<u64> {
        let presented = self
            .presented
            .max(self.submitted.saturating_sub(queued as u64));
        self.presented = presented;
        let mut started = Vec::new();
        while let Some(span) = self.spans.front().copied() {
            if presented <= span.start {
                break;
            }
            if self.track != Some(span.track) {
                started.push(span.track);
                self.track = Some(span.track);
            }
            let count = presented.min(span.end) - span.start;
            self.elapsed = rate::media_ms(span.offset + count * span.step, span.rate);
            self.output_elapsed = rate::media_ms((span.output_offset + count) * rate::UNIT, span.rate);
            self.generation = span.generation;
            if presented < span.end {
                break;
            }
            self.spans.pop_front();
        }
        started
    }
}

struct Engine<'a, A> {
    output: &'a mut A,
    epoch: Instant,
    next_id: u64,
    tracks: VecDeque<Track>,
    timeline: Timeline,
    format: Option<Format>,
    start_at: Option<Instant>,
    /// Silence still to be written for a timed pause.
    silence_ms: u32,
    silence_frames: usize,
    /// Where in the submitted audio the last hold or skip ends. Until the
    /// output gets there, the position doesn't show the correction.
    correction_end: Option<u64>,
    paused: bool,
    output_paused: bool,
    wait_for_deadline: bool,
    end_since: Option<Instant>,
    skip_ms: u32,
    /// The listening volume, as left and right gains.
    gain: [f64; 2],
    /// The output applies the listening volume, so samples only carry the
    /// track's own gain, which has to change with the track.
    device_volume: bool,
    enabled: bool,
    /// The power state last passed to [`Output::power`].
    power_told: Option<bool>,
    scratch: Vec<i32>,
    adaptive: Adaptive,
    route: Route,
    rebuffering: bool,
    sync_starved: bool,
    sync_recovery: Option<Instant>,
}

impl<'a, A: Output> Engine<'a, A> {
    fn new(output: &'a mut A, route: Route) -> Self {
        Self {
            output,
            epoch: Instant::now(),
            next_id: 0,
            tracks: VecDeque::new(),
            timeline: Timeline::default(),
            format: None,
            start_at: None,
            silence_ms: 0,
            silence_frames: 0,
            correction_end: None,
            paused: false,
            output_paused: false,
            wait_for_deadline: false,
            end_since: None,
            skip_ms: 0,
            gain: [1.0; 2],
            device_volume: false,
            enabled: true,
            power_told: None,
            scratch: Vec::new(),
            adaptive: Adaptive::new(Instant::now()),
            route,
            rebuffering: false,
            sync_starved: false,
            sync_recovery: None,
        }
    }

    fn run(&mut self, link: &mut Link, config: &Config, stop: &AtomicBool, session: u64) -> io::Result<()> {
        let mut heartbeat = Instant::now();
        let mut lost_since = None;
        while !stop.load(Ordering::Relaxed) {
            let seq = self.tracks.front().and_then(|t| t.generation);
            let handoff = link.poll(&self.route, config, session, seq)?;
            while let Some((command, data)) = link.message()? {
                self.message(link, command, &data, config)?;
            }
            if link.online() {
                lost_since = None;
            } else {
                let since = *lost_since.get_or_insert_with(Instant::now);
                let resumable = self.tracks.front().is_some_and(|t| t.input.transfer.resumable.load(Ordering::Relaxed));
                // The device's own copies play on without Trill.
                let local = !self.tracks.is_empty() && self.tracks.iter().all(|t| t.input.local);
                if !self.tracks.is_empty() && !local && (self.adaptive.max == 0 || !resumable) {
                    self.clear()?;
                    link.discard_events();
                }
                // The wait for Trill starts once they've finished.
                if local {
                    lost_since = Some(Instant::now());
                } else if since.elapsed() >= Duration::from_secs(u64::from(self.adaptive.max).max(15) + 15) {
                    return Err(io::Error::new(io::ErrorKind::NotConnected, "Trill did not reconnect"));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            if handoff {
                self.adaptive.update(Instant::now(), true, None, self.paused);
            }
            self.tick(link)?;
            // Playing its own copy alone, the player has little to tell Trill
            // between events: it doesn't send audio, and nothing is synced.
            let quiet = self.tracks.front().is_some_and(|t| t.input.local && !t.sync);
            if heartbeat.elapsed() >= Duration::from_secs(if quiet { 10 } else { 1 }) {
                self.survey(link);
                self.status(link, *b"STMt", 0);
                heartbeat = Instant::now();
            }
        }
        if link.online() {
            if link.extended {
                link.send(b"NEND", &[]);
            }
            link.send(b"BYE!", &[]);
        }
        Ok(())
    }

    fn jiffies(&self, now: Instant) -> u32 {
        (now.duration_since(self.epoch).as_millis() as u32).wrapping_add(1)
    }

    fn status(&self, link: &mut Link, event: [u8; 4], echo: u32) {
        let (received, buffered) = self.tracks.front().map_or((0, 0), |t| {
            (t.received, (t.frames() * t.format.frame_bytes()) as u32)
        });
        let packet = wire::stat(
            event,
            self.jiffies(Instant::now()),
            self.timeline.elapsed,
            echo,
            received,
            buffered,
        );
        link.status(packet);
        if event == *b"STMs" || event == *b"STMt" && echo != 0 {
            self.sync_status(link, u8::from(self.sync_starved));
        }
    }

    /// A hold or skip has been asked for and hasn't reached the output yet.
    fn correcting(&self) -> bool {
        self.silence_ms > 0
            || self.silence_frames > 0
            || self.skip_ms > 0
            || self.tracks.front().is_some_and(|track| track.sync_skip_ms > 0)
            || self.correction_end.is_some_and(|end| self.timeline.presented <= end)
    }

    /// Trill wants the sound heard now to be at `target` ms. Skip the
    /// difference from the audio still to be written: the queue ahead of it
    /// plays out first, so the write position is no measure of the distance.
    fn seek_heard(&mut self, target: u32) {
        if target > 0 && !self.correcting() {
            self.skip_ms = target.saturating_sub(self.timeline.elapsed).min(10_000);
        }
    }

    fn sync_status(&self, link: &mut Link, flags: u8) {
        let Some(seq) = self.timeline.generation.filter(|_| link.extended && link.online()) else { return };
        let mut payload = [0; 17];
        for (index, field) in [seq, self.jiffies(Instant::now()), self.timeline.elapsed, self.timeline.output_elapsed].into_iter().enumerate() {
            payload[index * 4..index * 4 + 4].copy_from_slice(&field.to_be_bytes());
        }
        let held = self.paused || self.correcting();
        payload[16] = flags | if held { 4 } else { 0 };
        link.send(b"NSYN", &payload);
    }

    fn survey(&mut self, link: &mut Link) {
        let mut failures = false;
        for track in &mut self.tracks {
            let count = track.input.transfer.failures.load(Ordering::Relaxed);
            failures |= count != track.failures;
            track.failures = count;
        }
        let current = self.tracks.front();
        let audio_rate = current.map_or(0, Track::wire_kbps);
        let throughput = current.map_or(0, |t| t.input.transfer.kbps.load(Ordering::Relaxed));
        self.adaptive.update(Instant::now(), failures, (throughput > 0).then_some((throughput, audio_rate)), self.paused);
        let buffered = self.tracks.iter().map(Track::buffered_ms).sum::<u32>();
        let target = if current.is_some_and(|t| t.input.transfer.resumable.load(Ordering::Relaxed)) {
            u32::from(self.adaptive.target()) * 1000
        } else { 0 };
        // Current audio takes priority over speculative audio at the next boundary.
        for (index, track) in self.tracks.iter().enumerate() {
            let rate = track.wire_kbps();
            let fill = if index == 0 { track.buffered_ms() } else { buffered };
            track.input.transfer.limit_kbps.store(self.adaptive.limit(rate, fill), Ordering::Relaxed);
        }
        if link.extended && link.online() {
            let limit = current.filter(|_| target > 0 && self.adaptive.max > 0)
                .map_or(0, |t| t.input.transfer.limit_kbps.load(Ordering::Relaxed));
            let retry = self.tracks.iter().any(|t| t.input.transfer.retrying.load(Ordering::Relaxed));
            let mut payload = [0; 17];
            for (index, field) in [buffered, target, throughput, limit].into_iter().enumerate() {
                payload[index * 4..index * 4 + 4].copy_from_slice(&field.to_be_bytes());
            }
            payload[16] = u8::from(self.rebuffering || !self.paused && current.is_some_and(|t| !t.ready_announced))
                | (u8::from(retry) << 1) | (u8::from(self.adaptive.target() > 3) << 2);
            link.send(b"NETW", &payload);
        }
    }

    fn message(
        &mut self,
        link: &mut Link,
        command: [u8; 4],
        data: &[u8],
        config: &Config,
    ) -> io::Result<()> {
        match &command {
            b"strm" => return self.control(link, data),
            b"stat" => self.status(link, *b"STMt", 0),
            b"nset" if data.len() == 5 => {
                let max = u16::from_be_bytes([data[0], data[1]]);
                self.adaptive.configure(max, u16::from_be_bytes([data[3], data[4]]));
                if data[2] != 0 {
                    link.handshake();
                }
            }
            b"nsyn" if data.len() == 13 => {
                let seq = fixed(data, 0).unwrap_or(0);
                if self.timeline.generation == Some(seq) {
                    self.seek_heard(fixed(data, 8).unwrap_or(0));
                }
                if let Some(track) = self.tracks.iter_mut().find(|track| track.generation == Some(seq)) {
                    let ppm = (fixed(data, 4).unwrap_or(0) as i32).clamp(-50_000, 50_000);
                    track.step = rate::UNIT.saturating_add_signed(i64::from(ppm));
                    track.sync = data[12] != 0;
                    if self.timeline.generation == Some(seq) && self.sync_recovery.is_some()
                        && !self.sync_starved
                    {
                        self.sync_recovery = None;
                    }
                }
            }
            b"nack" if let Some(serial) = fixed(data, 0) => link.acknowledge(serial),
            b"setd" if data == [0] => {
                let mut payload = vec![0];
                payload.extend_from_slice(config.name.as_bytes());
                payload.push(0);
                link.send(b"SETD", &payload);
            }
            b"audg" if data.len() >= 18 => {
                if config.host_volume {
                    self.gain = [1.0; 2];
                } else if data[8] != 0 {
                    self.gain = [fixed(data, 10).unwrap_or(0), fixed(data, 14).unwrap_or(0)]
                        .map(|gain| f64::from(gain) / 65_536.0);
                } else {
                    self.gain = [1.0; 2];
                }
                self.set_volume()?;
            }
            b"aude" if data.len() >= 2 => {
                self.enabled = data[1] != 0;
                self.set_volume()?;
                if self.power_told != Some(self.enabled) {
                    self.power_told = Some(self.enabled);
                    self.output.power(self.enabled);
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The listening volume, silent while the player is off.
    fn listening_gain(&self) -> [f64; 2] {
        if self.enabled { self.gain } else { [0.0; 2] }
    }

    fn set_volume(&mut self) -> io::Result<()> {
        self.device_volume = self.output.volume(self.listening_gain())?;
        Ok(())
    }

    fn control(&mut self, link: &mut Link, data: &[u8]) -> io::Result<()> {
        let interval = fixed(data, 14).unwrap_or(0);
        let now = Instant::now();
        match data.first().copied() {
            Some(b's') => {
                let start = match Start::from_payload(data, link.peer()?) {
                    Ok(start) => start,
                    Err(error) => {
                        eprintln!("SlimProto start rejected: {error}");
                        self.status(link, *b"STMn", 0);
                        return Ok(());
                    }
                };
                if !start.automatic || self.tracks.back().is_some_and(|t| !t.next_announced) {
                    self.clear()?;
                }
                if self.tracks.is_empty() {
                    self.wait_for_deadline = !start.automatic;
                    self.start_at = start.automatic.then_some(now);
                }
                if self.tracks.len() >= 2 {
                    self.status(link, *b"STMn", 0);
                    return Ok(());
                }
                self.end_since = None;
                self.next_id += 1;
                self.tracks.push_back(Track::open(self.next_id, start, self.route.clone())?);
                self.status(link, *b"STMc", 0)
            }
            Some(b'q') => {
                self.clear()?;
                link.discard_events();
                self.status(link, *b"STMf", 0)
            }
            Some(b'f') => {
                // In Trill this cancels a prefetched track without dropping
                // samples currently in the output device.
                if self.tracks.len() > 1 {
                    self.tracks.pop_back();
                    if let Some(track) = self.tracks.front_mut() {
                        track.next_announced = false;
                    }
                } else {
                    self.clear()?;
                }
                self.status(link, *b"STMf", 0)
            }
            Some(b'p') if interval > 0 => {
                // Silence goes in after the queued audio. Withholding audio
                // instead only drained the queue, which then filled again.
                if !self.tracks.is_empty() && !self.correcting() {
                    self.silence_ms = interval.min(10_000);
                }
            }
            Some(b'p') => {
                self.paused = true;
                self.output.pause(true)?;
                self.output_paused = true;
                self.status(link, *b"STMp", 0)
            }
            Some(b'u') => {
                let delta = if interval == 0 {
                    0
                } else {
                    interval.wrapping_sub(self.jiffies(now)) as i32
                };
                self.start_at = Some(now + Duration::from_millis(delta.max(0) as u64));
                self.wait_for_deadline = false;
                self.paused = false;
                self.silence_ms = 0;
                self.silence_frames = 0;
                self.status(link, *b"STMr", 0)
            }
            Some(b'a') => {
                self.skip_ms = self.skip_ms.saturating_add(interval).min(10_000);
            }
            Some(b't') => self.status(link, *b"STMt", interval),
            _ => {}
        }
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.tracks.clear();
        self.timeline = Timeline::default();
        self.format = None;
        self.start_at = None;
        self.silence_ms = 0;
        self.silence_frames = 0;
        self.correction_end = None;
        self.paused = false;
        self.output_paused = false;
        self.wait_for_deadline = false;
        self.end_since = None;
        self.skip_ms = 0;
        self.rebuffering = false;
        self.sync_starved = false;
        self.sync_recovery = None;
        self.output.clear()
    }

    fn tick(&mut self, link: &mut Link) -> io::Result<()> {
        let queued = if self.format.is_some() {
            self.output.queued_frames()?
        } else {
            0
        };
        if !self.timeline.present(queued).is_empty() {
            self.status(link, *b"STMs", 0);
        }
        let mut budget = if self.adaptive.max == 0 { 0 } else { self.adaptive.target() };
        for index in 0..self.tracks.len() {
            let track = &mut self.tracks[index];
            let was_open = track.opened;
            if let Err(error) = track.fill(budget) {
                eprintln!("PCM stream failed: {error}");
                self.clear()?;
                self.status(link, *b"STMn", 0);
                return Ok(());
            }
            budget = budget.saturating_sub(track.buffered_ms().div_ceil(1000).min(u32::from(u16::MAX)) as u16);
            if !was_open && track.opened {
                // Tell Trill this stream comes from the device's own copy.
                if track.input.local && link.extended && let Some(seq) = track.generation {
                    link.send(b"NLOC", &seq.to_be_bytes());
                }
                self.status(link, *b"STMe", 0);
            }
        }
        if let Some(track) = self.tracks.front_mut()
            && !track.ready_announced
            && track.ready()
        {
            track.ready_announced = true;
            if self.wait_for_deadline {
                self.status(link, *b"STMl", 0);
            }
        }

        // Warm a newly opened output before a scheduled group start.
        if self.format.is_none()
            && let Some(track) = self.tracks.front().filter(|track| track.ready_announced)
        {
            self.output.configure(track.format)?;
            self.format = Some(track.format);
        }

        let now = Instant::now();
        if self.paused
            || self.wait_for_deadline
            || self.start_at.is_some_and(|time| time > now)
        {
            return Ok(());
        }
        if self.output_paused {
            self.output.pause(false)?;
            self.output_paused = false;
        }

        if self
            .tracks
            .front()
            .is_some_and(|t| t.ended && !t.next_announced && self.timeline.track == Some(t.id))
        {
            self.tracks
                .front_mut()
                .expect("track exists")
                .next_announced = true;
            self.status(link, *b"STMd", 0);
        }

        if self
            .tracks
            .front()
            .is_some_and(|t| t.ended && t.frames() == 0)
        {
            if self.tracks.len() > 1 {
                self.tracks.pop_front();
                self.skip_ms = 0;
            } else if queued > 0 {
                self.output.finish()?;
            } else {
                let since = *self.end_since.get_or_insert(now);
                if now.duration_since(since) >= Duration::from_millis(150) {
                    self.tracks.pop_front();
                    self.end_since = None;
                    self.status(link, *b"STMu", 0);
                }
            }
        }

        let Some(track) = self.tracks.front().filter(|t| t.ready_announced) else {
            return Ok(());
        };
        let starved = track.sync && !track.ended && self.timeline.track == Some(track.id)
            && queued == 0 && track.frames() < 2;
        if starved != self.sync_starved {
            self.sync_starved = starved;
            if starved {
                self.sync_recovery = None;
                self.sync_status(link, 1);
            } else if track.sync && self.timeline.track == Some(track.id) {
                self.sync_recovery = Some(now + Duration::from_millis(120));
                self.sync_status(link, 2);
            }
        }
        if self.sync_recovery.is_some_and(|until| now < until) {
            return Ok(());
        }
        self.sync_recovery = None;
        let volume = if self.device_volume { [1.0; 2] } else { self.listening_gain() };
        let track = self.tracks.front_mut().expect("ready track exists");
        if self.adaptive.max > 0 && track.input.transfer.resumable.load(Ordering::Relaxed) && !track.ended {
            self.rebuffering |= queued == 0 && track.frames() == 0;
            if self.rebuffering && track.buffered_ms() < 750 {
                return Ok(());
            }
        }
        self.rebuffering = false;
        if self
            .format
            .is_none_or(|f| (f.rate, f.channels) != (track.format.rate, track.format.channels))
        {
            if queued > 0 {
                return Ok(());
            }
            self.output.configure(track.format)?;
            self.format = Some(track.format);
        }

        let channels = track.channels();
        if self.skip_ms > 0 {
            let seek = rate::media_ms(track.cursor, track.format.rate).saturating_add(self.skip_ms);
            track.sync_skip_ms = track.sync_skip_ms.max(seek);
            self.skip_ms = 0;
        }
        if track.sync_skip_ms > 0 {
            let target = u64::from(track.sync_skip_ms) * u64::from(track.format.rate) * (rate::UNIT / 1000);
            let skip = (target.saturating_sub(track.cursor) / rate::UNIT) as usize;
            let discard = skip.min(track.frames());
            track.samples.discard(discard * channels);
            track.cursor += discard as u64 * rate::UNIT;
            if skip > discard && !track.ended {
                return Ok(());
            }
            track.sync_skip_ms = 0;
            self.correction_end = Some(self.timeline.submitted);
        }
        let space = self.output.writable_frames(track.format, queued)?;
        if self.silence_ms > 0 {
            self.silence_frames = (u64::from(self.silence_ms) * u64::from(track.format.rate) / 1000) as usize;
            self.silence_ms = 0;
        }
        if self.silence_frames > 0 {
            let write = self.silence_frames.min(space);
            if write == 0 {
                return Ok(());
            }
            self.scratch.clear();
            self.scratch.resize(write * channels, 0);
            let accepted = self.output.write(&self.scratch)?;
            if accepted > write {
                return Err(io::Error::other("output accepted more frames than supplied"));
            }
            self.timeline.append_silence(track, accepted);
            track.rendered += accepted as u64;
            self.silence_frames -= accepted;
            if self.silence_frames == 0 {
                self.correction_end = Some(self.timeline.submitted);
            }
            return Ok(());
        }
        let phase = track.cursor % rate::UNIT;
        let write = rate::frames(track.frames(), space, phase, track.step, track.ended);
        if write == 0 {
            return Ok(());
        }
        self.scratch.clear();
        let gain = volume.map(|g| g * track.gain);
        rate::render(track.samples.iter().copied(), channels, phase, track.step, write, gain, &mut self.scratch);
        let accepted = self.output.write(&self.scratch)?;
        if accepted > write {
            return Err(io::Error::other("output accepted more frames than supplied"));
        }
        self.timeline.append(track, accepted);
        let advance = (accepted as u64 * track.step)
            .min(track.frames() as u64 * rate::UNIT - phase);
        track.samples.discard(((phase + advance) / rate::UNIT) as usize * channels);
        track.cursor += advance;
        track.rendered += accepted as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_excludes_output_queue_and_keeps_track_boundaries() {
        let mut timeline = Timeline {
            submitted: 3000,
            spans: VecDeque::from([
                Span {
                    track: 1,
                    start: 0,
                    end: 2000,
                    offset: 0,
                    output_offset: 0,
                    generation: None,
                    step: rate::UNIT,
                    rate: 1000,
                },
                Span {
                    track: 2,
                    start: 2000,
                    end: 3000,
                    offset: 0,
                    output_offset: 0,
                    generation: None,
                    step: rate::UNIT,
                    rate: 1000,
                },
            ]),
            ..Timeline::default()
        };
        assert_eq!(timeline.present(3000), []);
        assert_eq!(timeline.present(1100), [1]);
        assert_eq!(timeline.elapsed, 1900);
        assert_eq!(timeline.present(980), [2]);
        assert_eq!(timeline.elapsed, 20);
    }

    const RATE: usize = 8000;

    /// A device that keeps two seconds queued, like PulseAudio. The test
    /// moves its clock on, and reads what was heard from what was written.
    #[derive(Default)]
    struct Deep {
        written: Vec<i32>,
        played: usize,
        /// Applies the listening volume itself, and the volumes it was given.
        own_volume: bool,
        volumes: Vec<[f64; 2]>,
    }

    impl Output for Deep {
        fn configure(&mut self, _: Format) -> io::Result<()> {
            Ok(())
        }
        fn write(&mut self, samples: &[i32]) -> io::Result<usize> {
            self.written.extend_from_slice(samples);
            Ok(samples.len())
        }
        fn queued_frames(&mut self) -> io::Result<usize> {
            Ok(self.written.len() - self.played)
        }
        fn writable_frames(&mut self, _: Format, queued: usize) -> io::Result<usize> {
            Ok((2 * RATE).saturating_sub(queued).min(RATE / 10))
        }
        fn clear(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn volume(&mut self, gain: [f64; 2]) -> io::Result<bool> {
            self.volumes.push(gain);
            Ok(self.own_volume)
        }
    }

    fn test_config(server: SocketAddr) -> Config {
        Config { server, address: [2, 0, 0, 0, 0, 1], name: "Test".into(), local_volume: false, host_volume: false }
    }

    /// A stream whose samples count its frames, with a track gain.
    fn counting_stream(gain: f64) -> (Link, Track, Route) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut control, _) = listener.accept().unwrap();
            std::thread::spawn(move || while control.read(&mut [0; 1024]).is_ok_and(|n| n > 0) {});
            let (mut audio, _) = listener.accept().unwrap();
            let _ = audio.read(&mut [0; 1024]);
            let _ = audio.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
            let ramp: Vec<u8> = (1..=30 * RATE as i32).flat_map(i32::to_le_bytes).collect();
            let _ = audio.write_all(&ramp);
        });
        let route = Route::new(address);
        let link = Link::open(&route, &test_config(address), 1).unwrap();
        let start = Start {
            codec: wire::Codec::Pcm,
            format: Format { rate: RATE as u32, channels: 1, bits: 32, little_endian: true },
            threshold_ms: 0,
            threshold_frames: RATE,
            automatic: true,
            gain,
            address,
            request: b"GET /stream?player=x&seq=5 HTTP/1.0\r\n\r\n".to_vec(),
            generation: Some(5),
        };
        (link, Track::open(1, start, route.clone()).unwrap(), route)
    }

    /// Play a second at volume 0.5, a second at 0.25 and a second switched
    /// off, with a track gain of 0.5. Returns what the output was given.
    fn volumes_on(own_volume: bool) -> Deep {
        let (mut link, track, route) = counting_stream(0.5);
        let config = test_config(link.peer().unwrap());
        let mut output = Deep { own_volume, ..Deep::default() };
        let mut engine = Engine::new(&mut output, route);
        engine.tracks.push_back(track);
        for (second, (command, gain)) in [(b"audg", 0x8000_u32), (b"audg", 0x4000), (b"aude", 0)].into_iter().enumerate() {
            let mut data = [0; 18];
            if command == b"audg" {
                data[8] = 1;
                data[10..14].copy_from_slice(&gain.to_be_bytes());
                data[14..].copy_from_slice(&gain.to_be_bytes());
            }
            engine.message(&mut link, *command, &data, &config).unwrap();
            while engine.output.written.len() < (second + 1) * RATE {
                engine.tick(&mut link).unwrap();
            }
            engine.output.played = engine.output.written.len();
        }
        drop(engine);
        output
    }

    #[test]
    fn a_device_volume_leaves_only_the_track_gain_in_the_samples() {
        let output = volumes_on(true);
        assert_eq!(output.volumes, [[0.5; 2], [0.25; 2], [0.0; 2]]);
        for frame in [999, RATE + 999, 2 * RATE + 999] {
            assert_eq!(output.written[frame], (frame as i32 + 1) / 2);
        }
    }

    #[test]
    fn without_a_device_volume_the_samples_carry_it() {
        let output = volumes_on(false);
        assert_eq!(output.written[999], 1000 / 4);
        assert_eq!(output.written[RATE + 999], (RATE as i32 + 1000) / 8);
        assert_eq!(output.written[2 * RATE + 999], 0);
    }

    /// Play a stream whose samples count its frames through `Deep`.
    /// `correct` is sent after 3 s, and again every 0.5 s as an older server
    /// does. Returns how far the sound moved from where it would have been,
    /// in ms, once `settle` seconds have passed, and checks that the
    /// reported position is what was heard.
    fn shift_after(settle: usize, correct: impl Fn(&mut Engine<Deep>, &mut Link)) -> i64 {
        let (mut link, track, route) = counting_stream(1.0);
        let mut output = Deep::default();
        let mut engine = Engine::new(&mut output, route);
        engine.tracks.push_back(track);
        while engine.output.written.len() < 2 * RATE {
            engine.tick(&mut link).unwrap();
        }
        let end = (3 + settle) * 100;
        for step in 0..end {
            if step >= 300 && step % 50 == 0 && step < 300 + 150 {
                correct(&mut engine, &mut link);
            }
            engine.output.played += RATE / 100;
            engine.tick(&mut link).unwrap();
            while engine.output.written.len() - engine.output.played < 2 * RATE {
                engine.tick(&mut link).unwrap();
            }
        }
        assert!(!engine.correcting());
        let played = engine.output.played;
        let heard = i64::from(engine.output.written[played - 1]);
        assert!((heard / 8 - i64::from(engine.timeline.elapsed)).abs() <= 2);
        assert_eq!(engine.timeline.output_elapsed as usize, played / 8);
        (heard - played as i64) / 8
    }

    #[test]
    fn a_hold_delays_the_sound_through_a_deep_queue() {
        let shift = shift_after(5, |engine, link| {
            let mut data = [0; 24];
            data[0] = b'p';
            data[14..18].copy_from_slice(&410_u32.to_be_bytes());
            engine.control(link, &data).unwrap();
        });
        assert!((shift + 410).abs() <= 2, "moved {shift} ms");
    }

    #[test]
    fn a_catch_up_skips_what_was_asked_through_a_deep_queue() {
        let shift = shift_after(5, |engine, link| {
            let mut data = [0; 13];
            data[..4].copy_from_slice(&5_u32.to_be_bytes());
            // Still behind until the skip has been heard.
            let behind = if engine.timeline.elapsed < 5100 { 203 } else { 0 };
            data[8..12].copy_from_slice(&(engine.timeline.elapsed + behind).to_be_bytes());
            data[12] = 1;
            let config = test_config(link.peer().unwrap());
            engine.message(link, *b"nsyn", &data, &config).unwrap();
        });
        assert!((shift - 203).abs() <= 2, "moved {shift} ms");
    }
}

#[cfg(all(test, trill_fuzz))]
#[path = "../../fuzz/driver.rs"]
mod fuzz_driver;

#[cfg(all(test, trill_fuzz))]
fn exercise(data: &[u8]) {
    let Some((&kind, bytes)) = data.split_first() else { return };
    match kind % 3 {
        0 => wire::exercise_frames(bytes),
        1 => stream::exercise_http(bytes),
        _ => {
            let peer = "192.0.2.1:3483".parse().unwrap();
            if let Ok(start) = wire::Start::from_payload(bytes, peer) {
                assert_eq!(start.address.ip(), peer.ip());
                assert!(start.format.frame_bytes() > 0);
                assert!(!start.request.is_empty());
            }
        }
    }
}
