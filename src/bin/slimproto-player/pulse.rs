// SPDX-License-Identifier: Apache-2.0
//! Desktop output through libpulse, including PipeWire's PulseAudio server.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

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
    fn pa_stream_get_latency(stream: *mut c_void, usec: *mut u64, negative: *mut c_int) -> c_int;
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
    fn pa_operation_unref(operation: *mut c_void);
}

const CONTEXT_READY: c_int = 4;
const STREAM_READY: c_int = 2;
const INTERPOLATE_TIMING: c_int = 0x0002;
const AUTO_TIMING_UPDATE: c_int = 0x0008;
const SEEK_RELATIVE: c_int = 0;
const FRAME_SAMPLE_BYTES: usize = size_of::<i32>();
const NO_DATA: c_int = 16;
/// Audio the daemon holds for this stream. Shared audio services, such as
/// Home Assistant OS's, can't keep a short request topped up: a 100 ms target
/// there played milliseconds of sound at a time. Pause corks the stream, so
/// a long buffer doesn't delay it. Positions use the measured latency.
///
/// The Raspberry Pi I2S output under Home Assistant OS takes about 0.9 s
/// from each stream at a time (a 1.8 s card buffer in two fragments), so the
/// stream keeps two seconds, on top of the card's own buffer (no
/// ADJUST_LATENCY, which would shrink that).
const TARGET_MS: u32 = 2000;
/// Audio buffered before playback starts, and again after an underrun: more
/// than such a card takes at once, or it runs dry on every gulp (Kitchen ran
/// dry eight times a second with 100 ms, and its position stood still).
const START_MS: u32 = 1000;
/// Report underruns at most this often.
const UNDERRUN_REPORT: Duration = Duration::from_secs(10);

unsafe extern "C" fn underflow(_stream: *mut c_void, count: *mut c_void) {
    // The count lives in a Box owned by the Device, which outlives the stream.
    unsafe { &*count.cast::<AtomicU32>() }.fetch_add(1, Ordering::Relaxed);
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
    timing_since: Instant,
    corked: bool,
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
                c"Trill SlimProto".as_ptr(),
            )
        })
        .ok_or_else(|| io::Error::other("couldn't create PulseAudio context"))?;
        let device = Self {
            mainloop,
            context,
            stream: None,
            sink,
            name,
            rate: 0,
            frame_bytes: 0,
            submitted: 0,
            pending: 0,
            timing_since: Instant::now(),
            corked: false,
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
        Ok(device)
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
        let flags = INTERPOLATE_TIMING | AUTO_TIMING_UPDATE;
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
            pa_stream_connect_playback(stream, dest, &attr, flags, ptr::null(), ptr::null_mut())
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
        self.gaps.last_write = None;
        self.pump()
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
        let mut usec = 0;
        let mut negative = 0;
        let timing = unsafe { pa_stream_get_latency(stream, &mut usec, &mut negative) };
        if timing == 0 {
            let delay = (usec.saturating_mul(u64::from(self.rate))).div_ceil(1_000_000) as usize;
            self.pending = if negative != 0 {
                0
            } else {
                delay.min(self.submitted)
            };
            self.timing_since = Instant::now();
        } else if unsafe { pa_context_errno(self.context.as_ptr()) } != NO_DATA
            || self.timing_since.elapsed() >= Duration::from_secs(2)
        {
            return Err(self.error("measure playback latency"));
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
        // At startup the daemon may need a timing round trip. Until it
        // reports a cursor, preserve the last known pending count.
        Ok(self.pending)
    }

    fn clear(&mut self) -> io::Result<()> {
        if let Some(stream) = self.stream.take() {
            unsafe {
                pa_stream_disconnect(stream.as_ptr());
                pa_stream_unref(stream.as_ptr());
            }
        }
        self.submitted = 0;
        self.pending = 0;
        self.corked = false;
        self.gaps.last_write = None;
        Ok(())
    }
}
