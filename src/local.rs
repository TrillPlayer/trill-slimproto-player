// SPDX-License-Identifier: LGPL-2.1-only
//! Audio the device already holds (a download), played from the file instead
//! of fetched from Trill.
//!
//! The host lists its files with [`set_files`], each under the revision Trill
//! gives that file. A stream request may name a revision and a start point
//! (`&local=<revision>&ms=<ms>`). When the revision is listed here, the
//! player decodes its own copy from that point and opens no connection; when
//! it isn't, the request goes to Trill as usual, which serves the same audio.

use crate::decode;
use crate::stream::Part;
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Mutex;
use symphonia::core::{
    codecs::CODEC_TYPE_NULL,
    errors::Error,
    formats::{FormatOptions, SeekMode, SeekTo},
    io::MediaSourceStream,
    meta::MetadataOptions,
    probe::Hint,
    units::Time,
};

/// A file the player may play instead of streaming it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalFile {
    /// Trill's revision for the file (as its download manifest gives it).
    pub revision: String,
    pub path: PathBuf,
    /// Its MIME type, if known: a file saved without an extension needs it.
    pub mime: Option<String>,
}

static FILES: Mutex<Option<HashMap<String, LocalFile>>> = Mutex::new(None);

/// Replace the list of files the player may use instead of streaming.
pub fn set_files(files: impl IntoIterator<Item = LocalFile>) {
    let files = files.into_iter().map(|file| (clean(&file.revision).to_owned(), file)).collect();
    *FILES.lock().expect("local files mutex") = Some(files);
}

/// Whether the host has said it keeps files (even none yet).
pub(crate) fn enabled() -> bool {
    FILES.lock().expect("local files mutex").is_some()
}

fn clean(revision: &str) -> &str {
    revision.trim().trim_matches('"')
}

/// The file and start point a stream request names, if the file is here.
pub(crate) fn find(request: &[u8]) -> Option<(LocalFile, u32)> {
    let line = std::str::from_utf8(request).ok()?.lines().next()?;
    let query = line.split(' ').nth(1)?.split_once('?')?.1;
    let mut revision = None;
    let mut ms = 0;
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("local", value)) => revision = Some(value),
            Some(("ms", value)) => ms = value.parse().ok()?,
            _ => {}
        }
    }
    let revision = clean(revision?);
    let file = FILES.lock().expect("local files mutex").as_ref()?.get(revision)?.clone();
    file.path.is_file().then_some((file, ms))
}

/// Decode `path` from `ms` and pass the audio on, as a stream would.
pub(crate) fn run(local: &LocalFile, ms: u32, send: &SyncSender<Part>, cancelled: &AtomicBool) -> io::Result<()> {
    let file = File::open(&local.path)?;
    let source = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = local.path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(extension);
    }
    if let Some(mime) = &local.mime {
        hint.mime_type(mime);
    }
    let options = FormatOptions { enable_gapless: true, ..Default::default() };
    let probed = symphonia::default::get_probe()
        .format(&hint, source, &options, &MetadataOptions::default())
        .map_err(decode::failed)?;
    let mut format = probed.format;
    let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the file has no audio"))?;
    let (id, params) = (track.id, track.codec_params.clone());
    // Seeking lands on a packet at or before the point: what comes before
    // the point is decoded (so the decoder is primed) and dropped.
    let mut skip = 0.0;
    if ms > 0 {
        let time = Time::new(u64::from(ms / 1000), f64::from(ms % 1000) / 1000.0);
        let seeked = format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(id) })
            .map_err(decode::failed)?;
        if let Some(base) = params.time_base {
            let early = base.calc_time(seeked.required_ts.saturating_sub(seeked.actual_ts));
            skip = early.seconds as f64 + early.frac;
        }
    }
    if send.send(Part::Open).is_err() {
        return Ok(());
    }
    #[cfg(feature = "aac")]
    if params.codec == symphonia::core::codecs::CODEC_TYPE_AAC {
        let config = params.extra_data.as_deref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the AAC file has no decoder configuration"))?;
        let decoder = rusty_aac::AacDecoder::with_config_bytes(config)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("can't decode the audio: {e}")))?;
        return decode::aac::decode_frames(decoder, |frame| {
            loop {
                // A dropped stream stops the decoding at its next frame.
                if cancelled.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                match format.next_packet() {
                    Ok(packet) if packet.track_id() == id => {
                        frame.clear();
                        frame.extend_from_slice(&packet.data);
                        return Ok(Some(packet.data.len()));
                    }
                    Ok(_) => continue,
                    Err(Error::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
                    Err(e) => return Err(decode::failed(e)),
                }
            }
        }, skip, send);
    }
    let _ = cancelled;
    decode::play(&mut *format, id, &params, skip, |packet| packet.data.len(), send)
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// One second of 16-bit stereo at 8 kHz, each frame numbered.
    fn wav(path: &Path) {
        let frames = 8000u32;
        let mut data = Vec::new();
        data.extend_from_slice(b"RIFF");
        data.extend_from_slice(&(36 + frames * 4).to_le_bytes());
        data.extend_from_slice(b"WAVEfmt ");
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&2u16.to_le_bytes());
        data.extend_from_slice(&8000u32.to_le_bytes());
        data.extend_from_slice(&32000u32.to_le_bytes());
        data.extend_from_slice(&4u16.to_le_bytes());
        data.extend_from_slice(&16u16.to_le_bytes());
        data.extend_from_slice(b"data");
        data.extend_from_slice(&(frames * 4).to_le_bytes());
        for frame in 0..frames {
            let value = (frame % 30000) as i16;
            data.extend_from_slice(&value.to_le_bytes());
            data.extend_from_slice(&value.to_le_bytes());
        }
        std::fs::write(path, data).unwrap();
    }

    fn play(path: &Path, ms: u32) -> (u32, Vec<i32>) {
        let (send, parts) = std::sync::mpsc::sync_channel(100_000);
        let file = LocalFile { revision: String::new(), path: path.to_owned(), mime: Some("audio/wav".into()) };
        run(&file, ms, &send, &AtomicBool::new(false)).unwrap();
        drop(send);
        let (mut rate, mut samples) = (0, Vec::new());
        for part in parts {
            match part {
                Part::Format(f) => rate = f.rate,
                Part::Audio(s, _) => samples.extend(s),
                Part::Failed(e) => panic!("{e}"),
                _ => {}
            }
        }
        (rate, samples)
    }

    #[test]
    fn plays_a_listed_file_from_the_requested_point() {
        let dir = std::env::temp_dir().join(format!("trill-local-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Downloads are kept without an extension.
        let path = dir.join("7-1a2b");
        wav(&path);
        let file = LocalFile { revision: "\"7-a-b\"".into(), path: path.clone(), mime: Some("audio/wav".into()) };
        set_files([file.clone()]);
        assert!(enabled());
        assert_eq!(find(b"GET /stream.mp3?player=p&seq=3&local=7-a-b&ms=250 HTTP/1.0\r\n\r\n"), Some((file, 250)));
        assert_eq!(find(b"GET /stream.mp3?player=p&seq=3&local=7-a-c&ms=250 HTTP/1.0\r\n\r\n"), None);
        assert_eq!(find(b"GET /stream.mp3?player=p&seq=3 HTTP/1.0\r\n\r\n"), None);

        let (rate, samples) = play(&path, 0);
        assert_eq!((rate, samples.len()), (8000, 16000));
        // From 250 ms: frame 2000 first, to the end.
        let (_, samples) = play(&path, 250);
        assert_eq!(samples.len(), 12000);
        assert_eq!(samples[0], 2000 << 16);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod samples {
    /// `TRILL_LOCAL_SAMPLE=file TRILL_LOCAL_MS=60000 cargo test local_sample -- --nocapture`
    /// plays a file from a point and prints how much audio came out.
    #[test]
    fn local_sample() {
        let Ok(path) = std::env::var("TRILL_LOCAL_SAMPLE") else { return };
        let ms = std::env::var("TRILL_LOCAL_MS").ok().and_then(|ms| ms.parse().ok()).unwrap_or(0);
        let (send, parts) = std::sync::mpsc::sync_channel(1_000_000);
        let started = std::time::Instant::now();
        let file = super::LocalFile { revision: String::new(), path: path.into(), mime: std::env::var("TRILL_LOCAL_MIME").ok() };
        super::run(&file, ms, &send, &Default::default()).unwrap();
        drop(send);
        let (mut format, mut frames, mut bytes) = (None, 0, 0);
        for part in parts {
            match part {
                super::Part::Format(f) => format = Some(f),
                super::Part::Audio(s, b) => { frames += s.len(); bytes += b; }
                super::Part::Failed(e) => panic!("{e}"),
                _ => {}
            }
        }
        let f = format.expect("a format");
        println!("{} Hz, {} channels, {:.3} s after {ms} ms, {bytes} bytes, in {:?}", f.rate, f.channels,
            frames as f64 / f64::from(f.channels) / f64::from(f.rate), started.elapsed());
    }
}
