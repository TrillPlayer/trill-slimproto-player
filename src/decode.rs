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
    codecs::{CODEC_TYPE_NULL, DecoderOptions},
    errors::Error,
    formats::FormatOptions,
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
    if let Err(error) = decode(codec, reader, send) {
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
        Codec::Aac => "aac",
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
    let id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(failed)?;
    let mut shape: Option<(u32, usize)> = None;
    let mut buffer: Option<SampleBuffer<i32>> = None;
    let mut reported = 0;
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
        let samples: Vec<i32> = if channels == kept {
            buffer.samples().to_vec()
        } else {
            // Mono stays mono; more than two channels keep the front pair.
            buffer.samples().chunks_exact(channels).flat_map(|frame| frame[..kept].iter().copied()).collect()
        };
        let total = consumed.load(Ordering::Relaxed);
        if send.send(Part::Audio(samples, (total - reported) as usize)).is_err() {
            return Ok(());
        }
        reported = total;
    }
    if shape.is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the stream had no audio the player could decode"));
    }
    let _ = send.send(Part::End);
    Ok(())
}

fn failed(error: Error) -> io::Error {
    match error {
        Error::IoError(e) => e,
        other => io::Error::new(io::ErrorKind::InvalidData, format!("can't decode the audio: {other}")),
    }
}
