// SPDX-License-Identifier: Apache-2.0
//! Linux output using ALSA's nonblocking write and playback delay APIs.

use std::ffi::{CString, c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::io;
use std::ptr::{self, NonNull};

use trill_slimproto_player::{Format, Output};

#[link(name = "asound")]
unsafe extern "C" {
    fn snd_pcm_open(
        pcm: *mut *mut c_void,
        name: *const c_char,
        stream: c_int,
        flags: c_int,
    ) -> c_int;
    fn snd_pcm_close(pcm: *mut c_void) -> c_int;
    fn snd_pcm_format_value(name: *const c_char) -> c_int;
    fn snd_pcm_set_params(
        pcm: *mut c_void,
        format: c_int,
        access: c_int,
        channels: c_uint,
        rate: c_uint,
        resample: c_int,
        latency_us: c_uint,
    ) -> c_int;
    fn snd_pcm_writei(pcm: *mut c_void, buffer: *const c_void, frames: c_ulong) -> c_long;
    fn snd_pcm_delay(pcm: *mut c_void, frames: *mut c_long) -> c_int;
    fn snd_pcm_drop(pcm: *mut c_void) -> c_int;
    fn snd_pcm_prepare(pcm: *mut c_void) -> c_int;
    fn snd_pcm_recover(pcm: *mut c_void, error: c_int, quiet: c_int) -> c_int;
    fn snd_pcm_sw_params_malloc(params: *mut *mut c_void) -> c_int;
    fn snd_pcm_sw_params_free(params: *mut c_void);
    fn snd_pcm_sw_params_current(pcm: *mut c_void, params: *mut c_void) -> c_int;
    fn snd_pcm_sw_params_set_start_threshold(
        pcm: *mut c_void,
        params: *mut c_void,
        frames: c_ulong,
    ) -> c_int;
    fn snd_pcm_sw_params(pcm: *mut c_void, params: *mut c_void) -> c_int;
}

const PLAYBACK: c_int = 0;
const NONBLOCK: c_int = 1;
const RW_INTERLEAVED: c_int = 3;

pub struct Device {
    name: CString,
    device: Option<NonNull<c_void>>,
    channels: usize,
}

impl Device {
    pub fn new(name: &str) -> io::Result<Self> {
        Ok(Self {
            name: CString::new(name).map_err(io::Error::other)?,
            device: None,
            channels: 0,
        })
    }

    fn close(&mut self) {
        if let Some(device) = self.device.take() {
            // The device is owned by this Output and is open until close.
            unsafe { snd_pcm_close(device.as_ptr()) };
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.close();
    }
}

impl Output for Device {
    fn configure(&mut self, format: Format) -> io::Result<()> {
        self.close();
        let mut handle = ptr::null_mut();
        // ALSA fills in the handle on a successful open. The name remains live.
        check(unsafe { snd_pcm_open(&mut handle, self.name.as_ptr(), PLAYBACK, NONBLOCK) })?;
        let device =
            NonNull::new(handle).ok_or_else(|| io::Error::other("ALSA returned no device"))?;
        self.device = Some(device);
        self.channels = usize::from(format.channels);
        let sample = if cfg!(target_endian = "little") {
            c"S32_LE"
        } else {
            c"S32_BE"
        };
        // The sample format, access mode and handle are valid ALSA inputs.
        check(unsafe {
            snd_pcm_set_params(
                handle,
                snd_pcm_format_value(sample.as_ptr()),
                RW_INTERLEAVED,
                u32::from(format.channels),
                format.rate,
                1,
                40_000,
            )
        })?;

        let mut params = ptr::null_mut();
        // Set the start threshold below the engine's bounded write-ahead.
        check(unsafe { snd_pcm_sw_params_malloc(&mut params) })?;
        let result = unsafe {
            check(snd_pcm_sw_params_current(handle, params))
                .and_then(|_| check(snd_pcm_sw_params_set_start_threshold(handle, params, 1)))
                .and_then(|_| check(snd_pcm_sw_params(handle, params)))
        };
        unsafe { snd_pcm_sw_params_free(params) };
        result
    }

    fn write(&mut self, samples: &[i32]) -> io::Result<usize> {
        let device = self
            .device
            .ok_or_else(|| io::Error::other("PCM output has not opened"))?
            .as_ptr();
        // ALSA may only read the interleaved frames we supply in this call.
        let frames = unsafe {
            snd_pcm_writei(
                device,
                samples.as_ptr().cast(),
                (samples.len() / self.channels) as c_ulong,
            )
        };
        if frames >= 0 {
            return Ok(frames as usize);
        }
        if error(frames as c_int).kind() == io::ErrorKind::WouldBlock {
            return Ok(0);
        }
        check(unsafe { snd_pcm_recover(device, frames as c_int, 1) })?;
        Ok(0)
    }

    fn queued_frames(&mut self) -> io::Result<usize> {
        let Some(device) = self.device else {
            return Ok(0);
        };
        let mut delay = 0;
        let result = unsafe { snd_pcm_delay(device.as_ptr(), &mut delay) };
        if result < 0 {
            check(unsafe { snd_pcm_recover(device.as_ptr(), result, 1) })?;
            return Ok(0);
        }
        Ok(delay.max(0) as usize)
    }

    fn clear(&mut self) -> io::Result<()> {
        if let Some(device) = self.device {
            check(unsafe { snd_pcm_drop(device.as_ptr()) })?;
            check(unsafe { snd_pcm_prepare(device.as_ptr()) })?;
        }
        Ok(())
    }
}

fn error(code: c_int) -> io::Error {
    io::Error::from_raw_os_error(-code)
}

fn check(code: c_int) -> io::Result<()> {
    if code < 0 { Err(error(code)) } else { Ok(()) }
}
