// SPDX-License-Identifier: LGPL-2.1-only
//! Compressed audio (FLAC, MP3, AAC, Ogg Vorbis) decoded on the player, so
//! Trill can send files as they are instead of five times the data as PCM.
//!
//! The network thread writes what it receives into a pipe; this thread reads
//! the pipe as one continuous file, so a dropped and resumed connection
//! (which carries on from the byte it got to) is invisible here.

use crate::stream::Part;
use crate::wire::{Codec, Format};
use std::io::{self, Read};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
    mpsc::{Receiver, SyncSender},
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_NULL, CodecParameters, DecoderOptions},
    errors::Error,
    formats::{FormatOptions, FormatReader, Packet},
    io::{MediaSourceStream, ReadOnlySource},
    meta::MetadataOptions,
    probe::Hint,
};

/// The reading end of the pipe from the network thread.
pub struct PipeReader {
    rx: Mutex<Receiver<Vec<u8>>>,
    chunk: Vec<u8>,
    pos: usize,
    consumed: Arc<AtomicU64>,
}

impl PipeReader {
    pub fn new(rx: Receiver<Vec<u8>>) -> Self {
        Self { rx: Mutex::new(rx), chunk: Vec::new(), pos: 0, consumed: Arc::default() }
    }
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.chunk.len() {
            // The network thread hangs up at the end of the stream.
            match self.rx.get_mut().expect("pipe mutex").recv() {
                Ok(chunk) => (self.chunk, self.pos) = (chunk, 0),
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.chunk.len() - self.pos);
        out[..n].copy_from_slice(&self.chunk[self.pos..self.pos + n]);
        self.pos += n;
        self.consumed.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

pub fn run(codec: Codec, reader: PipeReader, send: &SyncSender<Part>) {
    #[cfg(feature = "aac")]
    let result = if codec == Codec::Aac { aac::decode(reader, send) } else { decode(codec, reader, send) };
    #[cfg(not(feature = "aac"))]
    let result = decode(codec, reader, send);
    if let Err(error) = result {
        let _ = send.send(Part::Failed(error));
    }
}

fn decode(codec: Codec, reader: PipeReader, send: &SyncSender<Part>) -> io::Result<()> {
    let consumed = reader.consumed.clone();
    let source = MediaSourceStream::new(Box::new(ReadOnlySource::new(reader)), Default::default());
    let mut hint = Hint::new();
    hint.with_extension(match codec {
        Codec::Flac => "flac",
        Codec::Mp3 => "mp3",
        #[cfg(feature = "aac")]
        Codec::Aac => unreachable!("AAC has its own decoder"),
        Codec::Ogg => "ogg",
        Codec::Pcm => unreachable!("PCM isn't decoded"),
    });
    let options = FormatOptions { enable_gapless: true, ..Default::default() };
    let probed = symphonia::default::get_probe()
        .format(&hint, source, &options, &MetadataOptions::default())
        .map_err(failed)?;
    let mut format = probed.format;
    let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the stream has no audio"))?;
    let (id, params) = (track.id, track.codec_params.clone());
    let mut reported = 0;
    play(&mut *format, id, &params, 0.0, |_| {
        let total = consumed.load(Ordering::Relaxed);
        let bytes = total - reported;
        reported = total;
        bytes as usize
    }, send)
}

/// Decode `id`'s packets from `format` with Symphonia and pass the audio on.
/// `skip`: seconds of audio to drop first (after a seek that landed early).
/// `bytes`: how much of the input a packet stands for.
pub(crate) fn play(
    format: &mut dyn FormatReader,
    id: u32,
    params: &CodecParameters,
    mut skip: f64,
    mut bytes: impl FnMut(&Packet) -> usize,
    send: &SyncSender<Part>,
) -> io::Result<()> {
    let mut decoder = symphonia::default::get_codecs()
        .make(params, &DecoderOptions::default())
        .map_err(failed)?;
    let mut shape: Option<(u32, usize)> = None;
    let mut buffer: Option<SampleBuffer<i32>> = None;
    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(failed(e)),
        };
        if packet.track_id() != id {
            continue;
        }
        let audio = match decoder.decode(&packet) {
            Ok(audio) => audio,
            // A damaged frame is skipped, as hardware players do.
            Err(Error::DecodeError(_)) => continue,
            Err(Error::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(failed(e)),
        };
        let spec = *audio.spec();
        let channels = spec.channels.count();
        if channels == 0 || audio.frames() == 0 {
            continue;
        }
        // The track's shape is set by its first audio; it doesn't change part-way.
        let (rate, kept) = *shape.get_or_insert_with(|| {
            let format = Format { rate: spec.rate, channels: channels.min(2) as u8, bits: 32, little_endian: cfg!(target_endian = "little") };
            let _ = send.send(Part::Format(format));
            (spec.rate, channels.min(2))
        });
        if channels < kept || !(1000..=768000).contains(&spec.rate)
            || audio.capacity() > (4 << 20) / channels || audio.frames() > audio.capacity() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid decoded audio buffer"));
        }
        if rate != spec.rate {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the sample rate changed part-way through"));
        }
        if buffer.as_ref().is_none_or(|b| b.capacity() < audio.capacity() * channels) {
            buffer = Some(SampleBuffer::new(audio.capacity() as u64, spec));
        }
        let buffer = buffer.as_mut().expect("sample buffer");
        buffer.copy_interleaved_ref(audio);
        let dropped = take_skip(&mut skip, rate, buffer.samples().len() / channels);
        let samples: Vec<i32> = if channels == kept {
            buffer.samples()[dropped * channels..].to_vec()
        } else {
            // Mono stays mono; more than two channels keep the front pair.
            buffer.samples()[dropped * channels..].chunks_exact(channels).flat_map(|frame| frame[..kept].iter().copied()).collect()
        };
        let size = bytes(&packet);
        if samples.is_empty() {
            continue;
        }
        if send.send(Part::Audio(samples, size)).is_err() {
            return Ok(());
        }
    }
    if shape.is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the stream had no audio the player could decode"));
    }
    let _ = send.send(Part::End);
    Ok(())
}

/// Of `frames` decoded at `rate`, how many fall in the `skip` seconds still
/// to drop; takes them off `skip`.
pub(crate) fn take_skip(skip: &mut f64, rate: u32, frames: usize) -> usize {
    if *skip <= 0.0 {
        return 0;
    }
    let wanted = (*skip * f64::from(rate)).round() as usize;
    let dropped = wanted.min(frames);
    *skip = if dropped < frames { 0.0 } else { *skip - frames as f64 / f64::from(rate) };
    dropped
}

pub(crate) fn failed(error: Error) -> io::Error {
    match error {
        Error::IoError(e) => e,
        other => io::Error::new(io::ErrorKind::InvalidData, format!("can't decode the audio: {other}")),
    }
}

/// AAC in ADTS frames (all Trill sends), with rusty_aac: AAC-LC, and HE-AAC
/// v1 (SBR) and v2 (PS), which Symphonia can't decode.
#[cfg(feature = "aac")]
pub(crate) mod aac {
    use super::{Part, PipeReader};
    use crate::wire::Format;
    use std::io::{self, Read};
    use std::sync::{atomic::Ordering, mpsc::SyncSender};


    /// HE-AAC in ADTS says only "AAC-LC at the core rate": the decoder finds
    /// SBR (twice the rate) and PS (stereo from mono) in the first frames, so
    /// the shape is taken from the frames after these.
    const SETTLE: usize = 3;

    pub fn decode(mut reader: PipeReader, send: &SyncSender<Part>) -> io::Result<()> {
        let consumed = reader.consumed.clone();
        let mut reported = 0;
        decode_frames(rusty_aac::AacDecoder::new(), |frame| {
            if !next_frame(&mut reader, frame)? {
                return Ok(None);
            }
            let total = consumed.load(Ordering::Relaxed);
            let bytes = total - reported;
            reported = total;
            Ok(Some(bytes as usize))
        }, 0.0, send)
    }

    /// Decode the frames `next` gives (it fills the frame and says how many
    /// input bytes it stands for, or None at the end) and pass the audio on,
    /// dropping the first `skip` seconds.
    pub(crate) fn decode_frames(
        mut decoder: rusty_aac::AacDecoder,
        mut next: impl FnMut(&mut Vec<u8>) -> io::Result<Option<usize>>,
        mut skip: f64,
        send: &SyncSender<Part>,
    ) -> io::Result<()> {
        let mut frame = Vec::with_capacity(8192);
        let mut shape: Option<(u32, usize)> = None;
        // The first frames, held until the shape is known.
        let mut early: Vec<(rusty_aac::DecodedAudio, usize)> = Vec::new();
        loop {
            let Some(bytes) = next(&mut frame)? else { break };
            let audio = match decoder.decode(&frame, None) {
                Ok(audio) => audio,
                // A damaged frame is skipped, as hardware players do.
                Err(_) => continue,
            };
            if audio.channels == 0 || audio.frames() == 0 || !(1000..=768_000).contains(&audio.sample_rate) {
                continue;
            }
            let batch = match shape {
                Some(_) => vec![(audio, bytes)],
                None => {
                    early.push((audio, bytes));
                    if early.len() < SETTLE {
                        continue;
                    }
                    let last = &early.last().expect("an early frame").0;
                    let kept = usize::from(last.channels).min(2);
                    let rate = last.sample_rate;
                    let format = Format { rate, channels: kept as u8, bits: 32, little_endian: cfg!(target_endian = "little") };
                    let _ = send.send(Part::Format(format));
                    shape = Some((rate, kept));
                    // Frames from before SBR or PS showed up don't fit: dropped.
                    std::mem::take(&mut early).into_iter().filter(|(a, _)| a.sample_rate == rate && usize::from(a.channels) >= kept).collect()
                }
            };
            let (rate, kept) = shape.expect("the shape is known");
            for (audio, bytes) in batch {
                if !send_audio(send, &audio, rate, kept, bytes, &mut skip)? {
                    return Ok(());
                }
            }
        }
        // A stream shorter than the settling frames.
        if shape.is_none() && let Some((last, _)) = early.last() {
            let (rate, kept) = (last.sample_rate, usize::from(last.channels).min(2));
            let _ = send.send(Part::Format(Format { rate, channels: kept as u8, bits: 32, little_endian: cfg!(target_endian = "little") }));
            shape = Some((rate, kept));
            for (audio, bytes) in early.iter().filter(|(a, _)| a.sample_rate == rate && usize::from(a.channels) >= kept) {
                if !send_audio(send, audio, rate, kept, *bytes, &mut skip)? {
                    return Ok(());
                }
            }
        }
        if shape.is_none() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the stream had no audio the player could decode"));
        }
        let _ = send.send(Part::End);
        Ok(())
    }

    /// Pass one decoded frame on. False when the player has stopped listening.
    fn send_audio(send: &SyncSender<Part>, audio: &rusty_aac::DecodedAudio, rate: u32, kept: usize, bytes: usize, skip: &mut f64) -> io::Result<bool> {
        let channels = usize::from(audio.channels);
        if rate != audio.sample_rate || channels < kept {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the AAC stream changed shape part-way through"));
        }
        let to_i32 = |v: f32| (f64::from(v.clamp(-1.0, 1.0)) * f64::from(i32::MAX)) as i32;
        let dropped = super::take_skip(skip, rate, audio.frames());
        let audio_samples = &audio.samples[dropped * channels..];
        if audio_samples.is_empty() {
            return Ok(true);
        }
        let samples: Vec<i32> = if channels == kept {
            audio_samples.iter().map(|&v| to_i32(v)).collect()
        } else {
            // More than two channels keep the front pair.
            audio_samples.chunks_exact(channels).flat_map(|f| f[..kept].iter().map(|&v| to_i32(v))).collect()
        };
        Ok(send.send(Part::Audio(samples, bytes)).is_ok())
    }

    /// Read the next whole ADTS frame into `frame`, skipping anything between
    /// frames. False at the end of the stream.
    fn next_frame(reader: &mut impl Read, frame: &mut Vec<u8>) -> io::Result<bool> {
        frame.clear();
        frame.resize(7, 0);
        if !fill(reader, &mut frame[..])? {
            return Ok(false);
        }
        loop {
            if let Ok(h) = rusty_aac::parse_adts(frame) && h.frame_length >= h.header_len {
                frame.resize(h.frame_length, 0);
                return fill(reader, &mut frame[7..]);
            }
            frame.remove(0);
            frame.push(0);
            if !fill(reader, &mut frame[6..])? {
                return Ok(false);
            }
        }
    }

    fn fill(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
        match reader.read_exact(buf) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
            Err(e) => Err(e),
        }
    }
}

#[cfg(all(test, feature = "aac"))]
mod aac_tests {
    use super::*;

    /// `TRILL_AAC_SAMPLE=file.aac cargo test aac_sample -- --nocapture`
    /// decodes an ADTS file (an HE-AAC radio segment, say) and prints its shape.
    #[test]
    fn aac_sample() {
        let Ok(path) = std::env::var("TRILL_AAC_SAMPLE") else { return };
        let bytes = std::fs::read(path).unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(4);
        tx.send(bytes).unwrap();
        drop(tx);
        let (send, parts) = std::sync::mpsc::sync_channel(100_000);
        run(Codec::Aac, PipeReader::new(rx), &send);
        drop(send);
        let mut frames = 0;
        let mut format = None;
        for part in parts {
            match part {
                Part::Format(f) => format = Some(f),
                Part::Audio(s, _) => frames += s.len(),
                Part::Failed(e) => panic!("{e}"),
                _ => {}
            }
        }
        let f = format.expect("a format");
        println!("{} Hz, {} channels, {:.2} s", f.rate, f.channels, frames as f64 / f.channels as f64 / f.rate as f64);
    }
}
