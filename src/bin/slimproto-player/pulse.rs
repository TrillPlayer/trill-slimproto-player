// SPDX-License-Identifier: Apache-2.0
//! Desktop output through libpulse, including PipeWire's PulseAudio server.

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_void};
use std::io;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use trill_slimproto_player::{Format, Output};

#[repr(C)]
struct SampleSpec {
    format: c_int,
    rate: u32,
    channels: u8,
}

#[repr(C)]
struct BufferAttr {
    maxlength: u32,
    tlength: u32,
    prebuf: u32,
    minreq: u32,
    fragsize: u32,
}

/// `pa_timing_info`: what the audio server last said about the stream.
#[repr(C)]
#[derive(Clone, Copy)]
struct TimingInfo {
    seconds: c_long,
    micros: c_long,
    synchronized_clocks: c_int,
    sink_usec: u64,
    source_usec: u64,
    transport_usec: u64,
    playing: c_int,
    write_index_corrupt: c_int,
    write_index: i64,
    read_index_corrupt: c_int,
    read_index: i64,
    configured_sink_usec: u64,
    configured_source_usec: u64,
    since_underrun: i64,
}

/// `pa_channel_map` and `pa_cvolume`: a count, then 32 values.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct PerChannel {
    channels: u8,
    values: [u32; 32],
}

/// The start of `pa_sink_info`, up to its flags.
#[repr(C)]
struct SinkInfo {
    name: *const c_char,
    index: u32,
    description: *const c_char,
    spec: SampleSpec,
    map: PerChannel,
    owner_module: u32,
    volume: PerChannel,
    mute: c_int,
    monitor_source: u32,
    monitor_source_name: *const c_char,
    latency: u64,
    driver: *const c_char,
    flags: c_int,
}

type SinkInfoCallback = unsafe extern "C" fn(*mut c_void, *const SinkInfo, c_int, *mut c_void);

#[link(name = "pulse")]
unsafe extern "C" {
    fn pa_mainloop_new() -> *mut c_void;
    fn pa_mainloop_free(mainloop: *mut c_void);
    fn pa_mainloop_get_api(mainloop: *mut c_void) -> *mut c_void;
    fn pa_mainloop_iterate(mainloop: *mut c_void, block: c_int, retval: *mut c_int) -> c_int;
    fn pa_context_new(api: *mut c_void, name: *const c_char) -> *mut c_void;
    fn pa_context_unref(context: *mut c_void);
    fn pa_context_connect(
        context: *mut c_void,
        server: *const c_char,
        flags: c_int,
        api: *const c_void,
    ) -> c_int;
    fn pa_context_disconnect(context: *mut c_void);
    fn pa_context_get_state(context: *const c_void) -> c_int;
    fn pa_context_errno(context: *const c_void) -> c_int;
    fn pa_strerror(code: c_int) -> *const c_char;
    fn pa_parse_sample_format(format: *const c_char) -> c_int;
    fn pa_stream_new(
        context: *mut c_void,
        name: *const c_char,
        spec: *const SampleSpec,
        map: *const c_void,
    ) -> *mut c_void;
    fn pa_stream_connect_playback(
        stream: *mut c_void,
        sink: *const c_char,
        attr: *const BufferAttr,
        flags: c_int,
        volume: *const c_void,
        sync_stream: *mut c_void,
    ) -> c_int;
    fn pa_stream_disconnect(stream: *mut c_void) -> c_int;
    fn pa_stream_unref(stream: *mut c_void);
    fn pa_stream_get_state(stream: *const c_void) -> c_int;
    fn pa_stream_writable_size(stream: *const c_void) -> usize;
    fn pa_stream_write(
        stream: *mut c_void,
        data: *const c_void,
        length: usize,
        free: Option<unsafe extern "C" fn(*mut c_void)>,
        offset: i64,
        seek: c_int,
    ) -> c_int;
    fn pa_stream_get_timing_info(stream: *mut c_void) -> *const TimingInfo;
    fn pa_stream_update_timing_info(
        stream: *mut c_void,
        callback: *const c_void,
        userdata: *mut c_void,
    ) -> *mut c_void;
    fn pa_stream_get_buffer_attr(stream: *mut c_void) -> *const BufferAttr;
    fn pa_stream_set_underflow_callback(
        stream: *mut c_void,
        callback: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
        userdata: *mut c_void,
    );
    fn pa_stream_cork(
        stream: *mut c_void,
        cork: c_int,
        callback: *const c_void,
        userdata: *mut c_void,
    ) -> *mut c_void;
    fn pa_stream_trigger(
        stream: *mut c_void,
        callback: *const c_void,
        userdata: *mut c_void,
    ) -> *mut c_void;
    fn pa_operation_unref(operation: *mut c_void);
    fn pa_operation_get_state(operation: *const c_void) -> c_int;
    fn pa_operation_cancel(operation: *mut c_void);
    fn pa_sw_volume_from_linear(gain: f64) -> u32;
    fn pa_stream_get_index(stream: *const c_void) -> u32;
    fn pa_context_set_sink_input_volume(
        context: *mut c_void,
        index: u32,
        volume: *const PerChannel,
        callback: *const c_void,
        userdata: *mut c_void,
    ) -> *mut c_void;
    fn pa_context_get_sink_info_by_name(
        context: *mut c_void,
        name: *const c_char,
        callback: SinkInfoCallback,
        userdata: *mut c_void,
    ) -> *mut c_void;
}

/// The audio service remembers a stream's volume under this name. Versions up
/// to 0.1.10 of the Home Assistant player were called "Trill SlimProto" and
/// leave the stream's volume as remembered, so sharing their name would make
/// them start almost silent after a downgrade.
const APPLICATION: &CStr = c"Trill Player";
const CONTEXT_READY: c_int = 4;
const STREAM_READY: c_int = 2;
const AUTO_TIMING_UPDATE: c_int = 0x0008;
const RELATIVE_VOLUME: c_int = 0x4_0000;
const SEEK_RELATIVE: c_int = 0;
const OPERATION_RUNNING: c_int = 0;
const SINK_FLAT_VOLUME: c_int = 0x0040;
const FRAME_SAMPLE_BYTES: usize = size_of::<i32>();
/// How often to ask the audio server where the stream has got to.
const TIMING_INTERVAL: Duration = Duration::from_millis(200);
/// Audio the daemon holds for this stream. Shared audio services, such as
/// Home Assistant OS's, can't keep a short request topped up: a 100 ms target
/// there played milliseconds of sound at a time. Pause corks the stream, so
/// a long buffer doesn't delay it. Positions use the measured latency.
///
/// The Raspberry Pi I2S output under Home Assistant OS takes about 0.9 s
/// from each stream at a time (a 1.8 s card buffer in two fragments), so the
/// stream keeps three, on top of the card's own buffer (no ADJUST_LATENCY,
/// which would shrink that).
const TARGET_MS: u32 = 3200;
/// Audio buffered before playback starts, and again after an underrun. It has
/// to be more than such a card takes at once, which is its whole buffer when
/// it starts. PulseAudio drops as much audio as it was short of, so with one
/// second here the Kitchen's card lost part of the second second of every
/// stream. PulseAudio itself keeps a sink's latency to 2 s.
const START_MS: u32 = 2100;
/// How often to ask for the end of the audio to be played.
const FINISH_INTERVAL: Duration = Duration::from_millis(250);
/// Report underruns at most this often.
const UNDERRUN_REPORT: Duration = Duration::from_secs(10);

unsafe extern "C" fn underflow(_stream: *mut c_void, count: *mut c_void) {
    // The count lives in a Box owned by the Device, which outlives the stream.
    unsafe { &*count.cast::<AtomicU32>() }.fetch_add(1, Ordering::Relaxed);
}

unsafe extern "C" fn sink_flags(_context: *mut c_void, info: *const SinkInfo, _end: c_int, flags: *mut c_void) {
    if let Some(info) = unsafe { info.as_ref() } {
        // An Option<c_int> on the stack of the caller, which waits for this.
        unsafe { *flags.cast::<Option<c_int>>() = Some(info.flags) };
    }
}

/// Linear left and right gains on PulseAudio's (cubic) volume scale.
fn stream_volume(gain: [f64; 2], channels: u8) -> PerChannel {
    let mut volume = PerChannel { channels, values: [0; 32] };
    for (value, gain) in volume.values.iter_mut().zip(gain).take(usize::from(channels)) {
        *value = unsafe { pa_sw_volume_from_linear(gain) };
    }
    volume
}

/// Where the stream is, from the audio server's own reports. Each gives the
/// frames that had left the device at a moment; in between, the device plays
/// at its rate. libpulse's interpolation isn't used: after every start it ran
/// up to 0.8 s out for 15 s or more on a card that takes 0.9 s at a time.
#[derive(Default)]
struct Cursor {
    /// Frames played at `epoch`, were it playing then, from recent reports.
    starts: VecDeque<i64>,
    /// Frames the device had taken when the stream last ran dry.
    dry: Option<i64>,
}

impl Cursor {
    /// A report that `played` frames had left the device, and `taken` had
    /// been handed to it, `at_us` microseconds after the epoch.
    fn report(&mut self, at_us: i64, played: i64, taken: i64, playing: bool, rate: u32) {
        if !playing {
            // What the device holds plays out; nothing follows it.
            self.dry = Some(taken);
            return;
        }
        if self.dry.take().is_some() {
            self.starts.clear();
        }
        self.starts.push_back(played - at_us * i64::from(rate) / 1_000_000);
        if self.starts.len() > 5 {
            self.starts.pop_front();
        }
    }

    /// Frames played by `now_us`, or None before the first sound.
    fn played(&self, now_us: i64, rate: u32) -> Option<i64> {
        let mut starts: Vec<_> = self.starts.iter().copied().collect();
        starts.sort_unstable();
        let start = starts.get(starts.len() / 2)?;
        let played = start + now_us * i64::from(rate) / 1_000_000;
        Some(self.dry.map_or(played, |taken| played.min(taken)).max(0))
    }
}

struct Mainloop(NonNull<c_void>);

impl Drop for Mainloop {
    fn drop(&mut self) {
        // The context and stream are released before this owner is dropped.
        unsafe { pa_mainloop_free(self.0.as_ptr()) };
    }
}

pub struct Device {
    mainloop: Mainloop,
    context: NonNull<c_void>,
    stream: Option<NonNull<c_void>>,
    sink: Option<CString>,
    name: CString,
    rate: u32,
    frame_bytes: usize,
    submitted: usize,
    pending: usize,
    epoch: Instant,
    cursor: Cursor,
    /// The last timing report used, by its timestamp.
    reported: (c_long, c_long),
    timing_asked: Instant,
    timing_since: Instant,
    finish_asked: Option<Instant>,
    corked: bool,
    /// The listening volume, and whether the stream carries it.
    gain: [f64; 2],
    stream_volume: bool,
    channels: u8,
    underflows: Box<AtomicU32>,
    underflow_report: Instant,
    /// Why playback ran dry, gathered between underrun reports.
    gaps: Gaps,
}

/// Timing of the engine's calls, to tell a slow loop from missing audio
/// when playback runs dry.
struct Gaps {
    last_tick: Option<Instant>,
    last_write: Option<Instant>,
    tick_ms: u128,
    write_ms: u128,
    /// Least audio queued in the daemon when the engine wrote, in ms.
    queued_ms: Option<u64>,
    written_ms: u64,
}

impl Gaps {
    fn new() -> Self {
        Self { last_tick: None, last_write: None, tick_ms: 0, write_ms: 0, queued_ms: None, written_ms: 0 }
    }
}

impl Device {
    pub fn new(sink: Option<&str>, name: &str) -> io::Result<Self> {
        let name = CString::new(name).map_err(io::Error::other)?;
        let sink = sink
            .map(CString::new)
            .transpose()
            .map_err(io::Error::other)?;
        let mainloop = Mainloop(
            NonNull::new(unsafe { pa_mainloop_new() })
                .ok_or_else(|| io::Error::other("couldn't create PulseAudio main loop"))?,
        );
        // All libpulse calls run on the same player thread. The simple
        // mainloop owns its API pointer for the lifetime of the context.
        let context = NonNull::new(unsafe {
            pa_context_new(
                pa_mainloop_get_api(mainloop.0.as_ptr()),
                APPLICATION.as_ptr(),
            )
        })
        .ok_or_else(|| io::Error::other("couldn't create PulseAudio context"))?;
        let mut device = Self {
            mainloop,
            context,
            stream: None,
            sink,
            name,
            rate: 0,
            frame_bytes: 0,
            submitted: 0,
            pending: 0,
            epoch: Instant::now(),
            cursor: Cursor::default(),
            reported: (0, 0),
            timing_asked: Instant::now(),
            timing_since: Instant::now(),
            finish_asked: None,
            corked: false,
            gain: [1.0; 2],
            stream_volume: false,
            channels: 0,
            underflows: Box::new(AtomicU32::new(0)),
            underflow_report: Instant::now(),
            gaps: Gaps::new(),
        };
        // A null address follows the desktop session's server and PULSE_SERVER.
        if unsafe { pa_context_connect(context.as_ptr(), ptr::null(), 0, ptr::null()) } < 0 {
            return Err(device.error("connect"));
        }
        device.wait("connect", CONTEXT_READY, || unsafe {
            pa_context_get_state(context.as_ptr())
        })?;
        device.stream_volume = device.separate_volumes();
        if !device.stream_volume {
            eprintln!("PulseAudio: the volume scales the samples, so changes wait for the queued audio");
        }
        Ok(device)
    }

    /// Whether a stream's volume leaves the sink's alone. With PulseAudio's
    /// flat volumes, turning up a stream turns up the whole sink.
    fn separate_volumes(&self) -> bool {
        let sink = self.sink.as_deref().unwrap_or(c"@DEFAULT_SINK@");
        let mut flags: Option<c_int> = None;
        let operation = unsafe {
            pa_context_get_sink_info_by_name(
                self.context.as_ptr(), sink.as_ptr(), sink_flags, ptr::from_mut(&mut flags).cast(),
            )
        };
        if operation.is_null() {
            return false;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while unsafe { pa_operation_get_state(operation) } == OPERATION_RUNNING
            && Instant::now() < deadline && self.pump().is_ok()
        {
            thread::sleep(Duration::from_millis(2));
        }
        // Once cancelled, the callback can't write to `flags` any more.
        unsafe {
            pa_operation_cancel(operation);
            pa_operation_unref(operation);
        }
        // `flags` was written through the pointer above.
        unsafe { ptr::read_volatile(&flags) }.is_some_and(|flags| flags & SINK_FLAT_VOLUME == 0)
    }

    fn pump(&self) -> io::Result<()> {
        if unsafe { pa_mainloop_iterate(self.mainloop.0.as_ptr(), 0, ptr::null_mut()) } < 0 {
            return Err(self.error("process events"));
        }
        Ok(())
    }

    fn wait(&self, action: &str, ready: c_int, state: impl Fn() -> c_int) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            self.pump()?;
            match state() {
                value if value == ready => return Ok(()),
                value if value == 0 || value > ready => return Err(self.error(action)),
                _ if Instant::now() >= deadline => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("PulseAudio: timed out waiting to {action}"),
                    ));
                }
                _ => thread::sleep(Duration::from_millis(2)),
            }
        }
    }

    fn error(&self, action: &str) -> io::Error {
        // The error description returned by libpulse has static lifetime.
        let text = unsafe { CStr::from_ptr(pa_strerror(pa_context_errno(self.context.as_ptr()))) };
        io::Error::other(format!(
            "PulseAudio: couldn't {action}: {}",
            text.to_string_lossy()
        ))
    }

    fn ready_stream(&self) -> io::Result<*mut c_void> {
        let stream = self
            .stream
            .ok_or_else(|| io::Error::other("PulseAudio stream is closed"))?
            .as_ptr();
        if unsafe { pa_stream_get_state(stream) } != STREAM_READY {
            return Err(self.error("use playback stream"));
        }
        Ok(stream)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let _ = self.clear();
        unsafe {
            pa_context_disconnect(self.context.as_ptr());
            pa_context_unref(self.context.as_ptr());
        }
    }
}

impl Output for Device {
    fn configure(&mut self, format: Format) -> io::Result<()> {
        self.clear()?;
        let native = if cfg!(target_endian = "little") {
            c"s32le"
        } else {
            c"s32be"
        };
        let spec = SampleSpec {
            format: unsafe { pa_parse_sample_format(native.as_ptr()) },
            rate: format.rate,
            channels: format.channels,
        };
        // libpulse copies the sample spec and name during stream creation.
        let stream = NonNull::new(unsafe {
            pa_stream_new(
                self.context.as_ptr(),
                self.name.as_ptr(),
                &spec,
                ptr::null(),
            )
        })
        .ok_or_else(|| self.error("create playback stream"))?;
        self.stream = Some(stream);
        self.rate = format.rate;
        self.channels = format.channels;
        self.frame_bytes = usize::from(format.channels) * FRAME_SAMPLE_BYTES;
        let frame_bytes = self.frame_bytes as u32;
        // Leave room for the audio server's processing quantum and resampling.
        // Playback positions use the measured latency, including this buffer.
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: (self.rate * TARGET_MS / 1000) * frame_bytes,
            prebuf: (self.rate * START_MS / 1000) * frame_bytes,
            minreq: (self.rate / 50) * frame_bytes,
            fragsize: u32::MAX,
        };
        // Naming the volume also overrides the one the server remembers from
        // an earlier stream of this player.
        let volume = stream_volume(self.gain, format.channels);
        let (flags, volume) = if self.stream_volume {
            (AUTO_TIMING_UPDATE | RELATIVE_VOLUME, ptr::from_ref(&volume).cast())
        } else {
            (AUTO_TIMING_UPDATE, ptr::null())
        };
        let dest = self.sink.as_ref().map_or(ptr::null(), |sink| sink.as_ptr());
        let stream = stream.as_ptr();
        unsafe {
            pa_stream_set_underflow_callback(
                stream,
                Some(underflow),
                ptr::from_ref::<AtomicU32>(&self.underflows).cast_mut().cast(),
            );
        }
        if unsafe {
            pa_stream_connect_playback(stream, dest, &attr, flags, volume, ptr::null_mut())
        } < 0
        {
            return Err(self.error("connect playback stream"));
        }
        self.wait("open playback stream", STREAM_READY, || unsafe {
            pa_stream_get_state(stream)
        })?;
        self.timing_since = Instant::now();
        let granted = unsafe { pa_stream_get_buffer_attr(stream) };
        if let Some(granted) = unsafe { granted.as_ref() } {
            let ms = |bytes: u32| u64::from(bytes) * 1000 / u64::from(self.rate * frame_bytes);
            eprintln!(
                "PulseAudio: {} Hz, {} ms buffer, starting after {} ms, topped up {} ms at a time",
                self.rate,
                ms(granted.tlength),
                ms(granted.prebuf),
                ms(granted.minreq)
            );
        }
        Ok(())
    }

    fn pause(&mut self, paused: bool) -> io::Result<()> {
        if paused == self.corked {
            return Ok(());
        }
        let Some(stream) = self.stream else {
            return Ok(());
        };
        let operation = unsafe {
            pa_stream_cork(stream.as_ptr(), c_int::from(paused), ptr::null(), ptr::null_mut())
        };
        if operation.is_null() {
            return Err(self.error(if paused { "pause playback" } else { "resume playback" }));
        }
        unsafe { pa_operation_unref(operation) };
        self.corked = paused;
        // Hold the position while paused, then wait for fresh reports.
        self.cursor = Cursor::default();
        self.gaps.last_write = None;
        self.pump()
    }

    fn volume(&mut self, gain: [f64; 2]) -> io::Result<bool> {
        if !self.stream_volume || gain == self.gain {
            return Ok(self.stream_volume);
        }
        self.gain = gain;
        if self.stream.is_some() {
            let stream = self.ready_stream()?;
            let operation = unsafe {
                pa_context_set_sink_input_volume(
                    self.context.as_ptr(), pa_stream_get_index(stream),
                    &stream_volume(gain, self.channels), ptr::null(), ptr::null_mut(),
                )
            };
            if operation.is_null() {
                return Err(self.error("set the volume"));
            }
            unsafe { pa_operation_unref(operation) };
            self.pump()?;
        }
        Ok(true)
    }

    fn writable_frames(&mut self, _format: Format, _queued: usize) -> io::Result<usize> {
        let stream = self.ready_stream()?;
        let bytes = unsafe { pa_stream_writable_size(stream) };
        if bytes == usize::MAX {
            return Err(self.error("query writable playback frames"));
        }
        // Accept at most 100 ms in one call even if the daemon requests more.
        Ok((bytes / self.frame_bytes).min(self.rate as usize / 10))
    }

    fn write(&mut self, samples: &[i32]) -> io::Result<usize> {
        let stream = self.ready_stream()?;
        let bytes = size_of_val(samples);
        let frames = bytes / self.frame_bytes;
        // Passing no free callback asks libpulse to copy the samples.
        if unsafe {
            pa_stream_write(
                stream,
                samples.as_ptr().cast(),
                bytes,
                None,
                0,
                SEEK_RELATIVE,
            )
        } < 0
        {
            return Err(self.error("write playback audio"));
        }
        let now = Instant::now();
        if let Some(last) = self.gaps.last_write.replace(now) {
            self.gaps.write_ms = self.gaps.write_ms.max(now.duration_since(last).as_millis());
        }
        let queued_ms = self.pending as u64 * 1000 / u64::from(self.rate.max(1));
        self.gaps.queued_ms = Some(self.gaps.queued_ms.map_or(queued_ms, |least| least.min(queued_ms)));
        self.gaps.written_ms += frames as u64 * 1000 / u64::from(self.rate.max(1));
        self.submitted += frames;
        self.pending += frames;
        Ok(frames)
    }

    fn queued_frames(&mut self) -> io::Result<usize> {
        let now = Instant::now();
        if let Some(last) = self.gaps.last_tick.replace(now) {
            self.gaps.tick_ms = self.gaps.tick_ms.max(now.duration_since(last).as_millis());
        }
        self.pump()?;
        let stream = self.ready_stream()?;
        if self.submitted == 0 {
            return Ok(0);
        }
        if self.timing_asked.elapsed() >= TIMING_INTERVAL {
            self.timing_asked = now;
            let operation = unsafe { pa_stream_update_timing_info(stream, ptr::null(), ptr::null_mut()) };
            if !operation.is_null() {
                unsafe { pa_operation_unref(operation) };
            }
        }
        if let Some(info) = unsafe { pa_stream_get_timing_info(stream).as_ref() } {
            let stamp = (info.seconds, info.micros);
            if stamp != self.reported && info.read_index_corrupt == 0 {
                self.reported = stamp;
                self.timing_since = now;
                if !self.corked {
                    let wall = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |t| t.as_micros() as i64);
                    // A report is milliseconds old; a longer age is a clock change.
                    let age = (wall - (stamp.0 as i64 * 1_000_000 + stamp.1 as i64)).clamp(0, 1_000_000);
                    let at = now.duration_since(self.epoch).as_micros() as i64 - age;
                    let taken = info.read_index / self.frame_bytes as i64;
                    let held = (info.sink_usec * u64::from(self.rate) / 1_000_000) as i64;
                    self.cursor.report(at, taken - held, taken, info.playing != 0, self.rate);
                }
            }
        }
        if self.timing_since.elapsed() >= Duration::from_secs(5) {
            return Err(self.error("measure playback latency"));
        }
        // At startup nothing has been heard yet. While paused, and until the
        // server reports again, the last known count stands.
        let now_us = now.duration_since(self.epoch).as_micros() as i64;
        if let Some(played) = self.cursor.played(now_us, self.rate) {
            self.pending = self.submitted.saturating_sub(played as usize);
        }
        if self.underflow_report.elapsed() >= UNDERRUN_REPORT {
            let count = self.underflows.swap(0, Ordering::Relaxed);
            if count > 0 {
                // A long tick gap means the player's loop stalled; a long write
                // gap with short ticks means it had no decoded audio to give.
                let gaps = &self.gaps;
                eprintln!(
                    "PulseAudio: playback ran dry {count} times in the last {} s \
                     (wrote {} ms; longest gap between ticks {} ms, between writes {} ms; \
                     least queued at a write {} ms)",
                    UNDERRUN_REPORT.as_secs(),
                    gaps.written_ms,
                    gaps.tick_ms,
                    gaps.write_ms,
                    gaps.queued_ms.map_or_else(|| "-".to_owned(), |ms| ms.to_string()),
                );
            }
            self.underflow_report = Instant::now();
            self.gaps = Gaps { last_tick: self.gaps.last_tick, last_write: self.gaps.last_write, ..Gaps::new() };
        }
        Ok(self.pending)
    }

    fn finish(&mut self) -> io::Result<()> {
        // With less than START_MS queued, the server would wait for more. It
        // goes back to waiting if the stream runs dry, so keep asking.
        if self.corked || self.finish_asked.is_some_and(|at| at.elapsed() < FINISH_INTERVAL) {
            return Ok(());
        }
        self.finish_asked = Some(Instant::now());
        let stream = self.ready_stream()?;
        let operation = unsafe { pa_stream_trigger(stream, ptr::null(), ptr::null_mut()) };
        if operation.is_null() {
            return Err(self.error("play the last of the audio"));
        }
        unsafe { pa_operation_unref(operation) };
        self.pump()
    }

    fn clear(&mut self) -> io::Result<()> {
        self.finish_asked = None;
        if let Some(stream) = self.stream.take() {
            unsafe {
                pa_stream_disconnect(stream.as_ptr());
                pa_stream_unref(stream.as_ptr());
            }
        }
        self.submitted = 0;
        self.pending = 0;
        self.corked = false;
        self.cursor = Cursor::default();
        self.gaps.last_write = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stream_volume_is_as_loud_as_scaled_samples() {
        #[link(name = "pulse")]
        unsafe extern "C" {
            fn pa_sw_volume_to_linear(volume: u32) -> f64;
        }
        // Trill's volumes 1 to 100, silence, and a gain above full level.
        for gain in [0.0, 0.0035, 0.0601, 0.25, 0.5, 1.0, 1.5] {
            let volume = stream_volume([gain, 0.0], 2);
            assert!((unsafe { pa_sw_volume_to_linear(volume.values[0]) } - gain).abs() < 1e-4);
            assert_eq!(volume.values[1], 0);
        }
        assert_eq!(stream_volume([1.0; 2], 1).values[..2], [0x10000, 0]);
    }

    #[test]
    fn the_position_follows_the_device_from_its_first_reports() {
        let mut cursor = Cursor::default();
        assert_eq!(cursor.played(0, 1000), None);
        // Nothing of the stream has reached the output for the first second.
        cursor.report(100_000, -900, 900, true, 1000);
        assert_eq!(cursor.played(500_000, 1000), Some(0));
        // The device takes 900 ms at a time; the position stays smooth, and
        // one bad report doesn't move it.
        cursor.report(700_000, -300, 900, true, 1000);
        cursor.report(900_000, 400, 1800, true, 1000);
        cursor.report(1_100_000, 100, 1800, true, 1000);
        assert_eq!(cursor.played(1_500_000, 1000), Some(500));
    }

    #[test]
    fn the_position_stops_at_the_end_and_resumes_after_running_dry() {
        let mut cursor = Cursor::default();
        cursor.report(0, 0, 1000, true, 1000);
        cursor.report(500_000, 0, 1000, false, 1000);
        assert_eq!(cursor.played(800_000, 1000), Some(800));
        assert_eq!(cursor.played(5_000_000, 1000), Some(1000));
        cursor.report(6_000_000, 1000, 2000, true, 1000);
        assert_eq!(cursor.played(6_300_000, 1000), Some(1300));
    }
}
