// SPDX-License-Identifier: LGPL-2.1-only
use crate::decode::{self, PipeReader};
use crate::wire::{self, Codec, Format, Start};
use crate::network::{Route, Transfer, temporary};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender},
};
use std::thread;
use std::time::{Duration, Instant};

pub enum Part {
    Open,
    /// Compressed audio's real format, found by the decoder before its audio.
    Format(Format),
    Audio(Vec<i32>, usize),
    End,
    Failed(io::Error),
}

pub struct Stream {
    pub parts: Receiver<Part>,
    pub transfer: Arc<Transfer>,
    /// Played from the device's own copy: nothing comes over the network.
    pub local: bool,
    cancelled: Arc<AtomicBool>,
    socket: Arc<Mutex<Option<TcpStream>>>,
}

impl Stream {
    pub fn open(start: Start, route: Route) -> io::Result<Self> {
        let (send, parts) = mpsc::sync_channel(4);
        let cancelled = Arc::new(AtomicBool::new(false));
        let socket = Arc::new(Mutex::new(None));
        let worker_cancel = cancelled.clone();
        let worker_socket = socket.clone();
        let transfer = Arc::new(Transfer::default());
        let worker_transfer = transfer.clone();
        if let Some((file, ms)) = crate::local::find(&start.request) {
            thread::Builder::new()
                .name("slimproto local file".into())
                .spawn(move || {
                    if let Err(error) = crate::local::run(&file, ms, &send, &worker_cancel)
                        && !worker_cancel.load(Ordering::Relaxed)
                    {
                        let _ = send.send(Part::Failed(error));
                    }
                })?;
            return Ok(Self { parts, transfer, local: true, cancelled, socket });
        }
        let sink = if start.codec == Codec::Pcm {
            Sink::Pcm(start.format)
        } else {
            let (pipe, chunks) = mpsc::sync_channel(8);
            let (codec, decoded) = (start.codec, send.clone());
            thread::Builder::new()
                .name("slimproto decoder".into())
                .spawn(move || decode::run(codec, PipeReader::new(chunks), &decoded))?;
            Sink::Pipe(pipe)
        };
        thread::Builder::new()
            .name("slimproto input".into())
            .spawn(move || {
                if let Err(error) = receive(start, &route, &send, &sink, &worker_cancel, &worker_socket, &worker_transfer)
                    && !worker_cancel.load(Ordering::Relaxed)
                {
                    let _ = send.send(Part::Failed(error));
                }
            })?;
        Ok(Self {
            parts,
            transfer,
            local: false,
            cancelled,
            socket,
        })
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(socket) = self.socket.lock().expect("stream socket mutex").take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        // Dropping the receiver also releases a sender blocked by backpressure.
    }
}

/// Where received audio goes: unpacked here (PCM), or on to the decoder.
enum Sink {
    Pcm(Format),
    Pipe(SyncSender<Vec<u8>>),
}

impl Sink {
    /// How many bytes make a whole unit of audio.
    fn unit(&self) -> usize {
        match self {
            Sink::Pcm(format) => format.frame_bytes(),
            Sink::Pipe(_) => 1,
        }
    }

    /// False when nobody wants the audio any more.
    fn audio(&self, send: &SyncSender<Part>, bytes: &[u8]) -> bool {
        match self {
            Sink::Pcm(format) => send.send(Part::Audio(unpack(*format, bytes), bytes.len())).is_ok(),
            Sink::Pipe(pipe) => pipe.send(bytes.to_vec()).is_ok(),
        }
    }

    fn end(&self, send: &SyncSender<Part>) {
        // The decoder says when it has finished, once the pipe closes.
        if let Sink::Pcm(_) = self {
            let _ = send.send(Part::End);
        }
    }
}

fn receive(
    start: Start,
    route: &Route,
    send: &SyncSender<Part>,
    sink: &Sink,
    cancelled: &AtomicBool,
    active: &Mutex<Option<TcpStream>>,
    transfer: &Transfer,
) -> io::Result<()> {
    let mut received = 0;
    let mut opened = false;
    let extended = start.generation.is_some() && start.request.windows(8).any(|w| w == b"&native=");
    let mut retry_since = None;
    while !cancelled.load(Ordering::Relaxed) {
        let (peer, generation) = route.current();
        let result = (|| {
            let peer = peer.ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no route to Trill"))?;
            let address = std::net::SocketAddr::new(peer.ip(), start.address.port());
            let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
            socket.set_read_timeout(Some(Duration::from_secs(if received > 0 { 15 } else { 5 })))?;
            socket.set_write_timeout(Some(Duration::from_secs(1)))?;
            {
                let mut slot = active.lock().expect("stream socket mutex");
                if cancelled.load(Ordering::Relaxed) {
                    return Ok(());
                }
                *slot = Some(socket.try_clone()?);
            }
            if received > 0 {
                let space = start.request[4..].iter().position(|&b| b == b' ')
                    .map(|pos| pos + 4).ok_or_else(|| wire::invalid("invalid PCM resume URL"))?;
                socket.write_all(&start.request[..space])?;
                write!(socket, "&offset={received}")?;
                socket.write_all(&start.request[space..])?;
            } else {
                socket.write_all(&start.request)?;
            }
            let mut input = BufReader::new(socket);
            let head = read_head(&mut input)?;
            if extended && !head.framed {
                return Err(wire::invalid("Trill sent an unframed resumable stream"));
            }
            transfer.resumable.store(head.framed, Ordering::Relaxed);
            if !opened {
                if send.send(Part::Open).is_err() {
                    return Ok(());
                }
                opened = true;
            }
            let mut body = Body { input, remaining: head.length, framed: head.framed, chunk: 0 };
            let mut active_read = Duration::ZERO;
            let mut sampled = 0;
            let mut pace = Instant::now();
            let mut raw = [0; 8192];
            let mut carry = 0;
            let frame_bytes = sink.unit();
            loop {
                if route.current().1 != generation {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "audio route changed"));
                }
                let before = Instant::now();
                let n = body.read(&mut raw[carry..])?;
                active_read += before.elapsed();
                if n == 0 {
                    if carry != 0 {
                        return Err(wire::invalid("PCM stream ended mid-frame"));
                    }
                    sink.end(send);
                    return Ok(());
                }
                if received == 0 || transfer.retrying.load(Ordering::Relaxed) {
                    body.input.get_ref().set_read_timeout(Some(Duration::from_secs(2)))?;
                }
                transfer.retrying.store(false, Ordering::Relaxed);
                retry_since = None;
                sampled += n as u64;
                if sampled >= 256 * 1024 || active_read >= Duration::from_millis(500) {
                    transfer.rate(sampled, active_read);
                    sampled = 0;
                    active_read = Duration::ZERO;
                }
                let total = carry + n;
                let aligned = total / frame_bytes * frame_bytes;
                if aligned > 0 && !sink.audio(send, &raw[..aligned]) {
                    return Ok(());
                }
                received += aligned as u64;
                raw.copy_within(aligned..total, 0);
                carry = total - aligned;
                let limit = u64::from(transfer.limit_kbps.load(Ordering::Relaxed));
                if limit > 0 && head.framed {
                    pace = pace.max(before) + Duration::from_micros(8_000 * n as u64 / limit);
                    thread::sleep(pace.saturating_duration_since(Instant::now()));
                }
            }
        })();
        active.lock().expect("stream socket mutex").take();
        match result {
            Ok(()) => return Ok(()),
            Err(err) if !extended || !temporary(&err) => return Err(err),
            Err(err) => {
                let since = *retry_since.get_or_insert_with(|| {
                    transfer.failures.fetch_add(1, Ordering::Relaxed);
                    transfer.kbps.store(0, Ordering::Relaxed);
                    Instant::now()
                });
                if since.elapsed() >= Duration::from_secs(315) {
                    return Err(err);
                }
                transfer.retrying.store(true, Ordering::Relaxed);
                thread::sleep(Duration::from_millis(250));
            }
        }
    }
    Ok(())
}

struct Body<R> {
    input: R,
    remaining: Option<u64>,
    framed: bool,
    chunk: usize,
}

impl<R: Read> Body<R> {
    fn read(&mut self, raw: &mut [u8]) -> io::Result<usize> {
        if self.framed && self.chunk == 0 {
            let mut length = [0; 4];
            self.input.read_exact(&mut length)?;
            self.chunk = u32::from_be_bytes(length) as usize;
            if self.chunk > 1024 * 1024 {
                return Err(wire::invalid("oversized PCM block"));
            }
            if self.chunk == 0 {
                return Ok(0);
            }
        }
        let remaining = self.remaining.unwrap_or(u64::MAX);
        let block = if self.framed { self.chunk } else { raw.len() };
        let limit = (raw.len().min(block) as u64).min(remaining) as usize;
        if limit == 0 {
            return Ok(0);
        }
        let n = self.input.read(&mut raw[..limit])?;
        if n == 0 && (self.framed || self.remaining.is_some()) {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "audio connection ended mid-stream"));
        }
        if self.framed {
            self.chunk -= n;
        }
        if let Some(remaining) = &mut self.remaining {
            *remaining -= n as u64;
        }
        Ok(n)
    }
}

#[derive(Default)]
struct Head {
    length: Option<u64>,
    framed: bool,
}

fn read_head(input: &mut impl BufRead) -> io::Result<Head> {
    let mut limited = input.take(32 * 1024);
    let mut line = String::new();
    limited.read_line(&mut line)?;
    let mut status = line.split_whitespace();
    let proto = status.next();
    let code = status.next();
    if matches!(code, Some("404" | "403" | "401")) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "PCM stream is no longer available"));
    }
    if line.is_empty() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "audio connection ended before its headers"));
    }
    if !matches!(proto, Some("HTTP/1.0" | "HTTP/1.1")) || code != Some("200") {
        return Err(wire::invalid("PCM stream returned an HTTP error"));
    }
    let mut head = Head::default();
    loop {
        line.clear();
        if limited.read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete PCM response header"));
        }
        if line == "\r\n" {
            return Ok(head);
        }
        if let Some((name, value)) = line.trim_end().split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                let parsed = value
                    .trim()
                    .parse()
                    .map_err(|_| wire::invalid("invalid stream Content-Length"))?;
                if head.length.is_some_and(|previous| previous != parsed) {
                    return Err(wire::invalid("conflicting stream Content-Length headers"));
                }
                head.length = Some(parsed);
            }
            if name.eq_ignore_ascii_case("x-trill-pcm") {
                head.framed = value.trim() == "framed";
            }
            if name.eq_ignore_ascii_case("transfer-encoding")
                && !value.trim().eq_ignore_ascii_case("identity")
            {
                return Err(wire::invalid(
                    "the PCM stream must use HTTP identity transfer",
                ));
            }
        }
    }
}

fn unpack(format: Format, input: &[u8]) -> Vec<i32> {
    input
        .chunks_exact(usize::from(format.bits / 8))
        .map(|sample| match (sample, format.little_endian) {
            ([a, b], true) => i32::from(i16::from_le_bytes([*a, *b])) << 16,
            ([a, b], false) => i32::from(i16::from_be_bytes([*a, *b])) << 16,
            ([a, b, c], true) => i32::from_le_bytes([0, *a, *b, *c]),
            ([a, b, c], false) => i32::from_be_bytes([*a, *b, *c, 0]),
            ([a, b, c, d], true) => i32::from_le_bytes([*a, *b, *c, *d]),
            ([a, b, c, d], false) => i32::from_be_bytes([*a, *b, *c, *d]),
            _ => unreachable!("stream format was validated"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_24_bit_audio_preserves_precision_and_sign() {
        let format = Format {
            rate: 44_100,
            channels: 2,
            bits: 24,
            little_endian: true,
        };
        assert_eq!(
            unpack(format, &[0x14, 0x28, 0x3c, 0x00, 0x00, 0x80]),
            [0x3c281400, i32::MIN]
        );
    }

    #[test]
    fn leaves_pcm_bytes_after_headers() {
        let mut stream = BufReader::new(&b"HTTP/1.0 200 OK\r\nContent-Length: 3\r\n\r\nabc"[..]);
        assert_eq!(read_head(&mut stream).unwrap().length, Some(3));
        let mut data = Vec::new();
        stream.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"abc");
    }

    #[test]
    fn framed_eof_requires_a_terminal_block() {
        let mut raw = [0; 8];
        let mut body = Body { input: &b"\0\0\0\x04abcd\0\0\0\0"[..], remaining: None, framed: true, chunk: 0 };
        assert_eq!(body.read(&mut raw).unwrap(), 4);
        assert_eq!(body.read(&mut raw).unwrap(), 0);
        body.input = &b"\0\0\0\x04ab"[..];
        assert_eq!(body.read(&mut raw).unwrap(), 2);
        assert_eq!(body.read(&mut raw).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
}

#[cfg(all(test, trill_fuzz))]
pub(crate) fn exercise_http(mut bytes: &[u8]) {
    let Ok(head) = read_head(&mut bytes) else { return };
    let mut body = Body { input: bytes, remaining: head.length, framed: head.framed, chunk: 0 };
    let mut buf = [0; 127];
    let mut total = 0;
    while let Ok(n) = body.read(&mut buf) {
        if n == 0 { break; }
        total += n;
        assert!(total <= bytes.len());
        assert!(head.length.is_none_or(|len| total as u64 <= len));
    }
}
