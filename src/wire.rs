// SPDX-License-Identifier: LGPL-2.1-only
//! SlimProto framing and the PCM player's subset of messages.
//! Packet layouts are based on https://lyrion.org/reference/slimproto-protocol/.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};

pub const BUFFER_BYTES: usize = 512 * 1024;

pub struct FrameReader {
    pending: Vec<u8>,
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    pub fn receive(&mut self, link: &mut TcpStream) -> io::Result<()> {
        let mut scratch = [0; 4096];
        match link.read(&mut scratch) {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server disconnected",
            )),
            Ok(size) => {
                self.pending.extend_from_slice(&scratch[..size]);
                Ok(())
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    pub fn next(&mut self) -> io::Result<Option<([u8; 4], Vec<u8>)>> {
        if self.pending.len() < 2 {
            return Ok(None);
        }
        let length = usize::from(u16::from_be_bytes([self.pending[0], self.pending[1]]));
        if length < 4 {
            return Err(invalid("short SlimProto frame"));
        }
        if self.pending.len() - 2 < length {
            return Ok(None);
        }
        let command = self.pending[2..6].try_into().expect("four bytes");
        let payload = self.pending[6..length + 2].to_vec();
        self.pending.drain(..length + 2);
        Ok(Some((command, payload)))
    }
}

pub fn send(mut link: impl Write, command: &[u8; 4], body: &[u8]) -> io::Result<()> {
    let length = u32::try_from(body.len()).map_err(|_| invalid("frame too large"))?;
    let mut packet = Vec::with_capacity(8 + body.len());
    packet.extend_from_slice(command);
    packet.extend_from_slice(&length.to_be_bytes());
    packet.extend_from_slice(body);
    link.write_all(&packet)
}

pub fn hello(id: [u8; 6], local_volume: bool, session: u64, resume: Option<u32>) -> Vec<u8> {
    let mut payload = vec![0; 36];
    // Device class 12 is a software player with the extended HELO.
    payload[0] = 12;
    payload[1] = 1;
    payload[2..8].copy_from_slice(&id);
    payload.extend_from_slice(b"Model=trill-player,ModelName=Trill Rust Player,MaxSampleRate=48000,AccuratePlayPoints=1,TrillSync=1,flc,mp3");
    // `heaac`: Trill's own token for a player that decodes HE-AAC v1 and v2
    // too, so Trill can send those streams as they come.
    #[cfg(feature = "aac")]
    payload.extend_from_slice(b",aac,heaac");
    payload.extend_from_slice(b",ogg,pcm");
    // Trill may name a file the player keeps (a download) for it to play
    // instead of streaming it.
    if crate::local::enabled() {
        payload.extend_from_slice(b",TrillLocal=1");
    }
    if local_volume {
        payload.extend_from_slice(b",LocalVolume=1");
    }
    payload.extend_from_slice(format!(",TrillSession={session:016x}").as_bytes());
    if let Some(seq) = resume {
        payload.extend_from_slice(format!(",ResumeSeq={seq}").as_bytes());
    }
    payload
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Format {
    pub rate: u32,
    pub channels: u8,
    pub bits: u8,
    pub little_endian: bool,
}

impl Format {
    pub fn frame_bytes(self) -> usize {
        usize::from(self.channels) * usize::from(self.bits / 8)
    }
}

/// How the audio is sent: raw PCM, or a file format the player decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    Pcm,
    Flac,
    Mp3,
    #[cfg(feature = "aac")]
    Aac,
    Ogg,
}

pub struct Start {
    pub codec: Codec,
    /// For PCM, the stream's format. For compressed audio, a placeholder
    /// until the decoder finds the real one.
    pub format: Format,
    /// For compressed audio, how much decoded sound to gather before starting.
    pub threshold_ms: u32,
    pub threshold_frames: usize,
    pub automatic: bool,
    pub gain: f64,
    pub address: SocketAddr,
    pub request: Vec<u8>,
    pub generation: Option<u32>,
}

impl Start {
    pub fn from_payload(data: &[u8], peer: SocketAddr) -> io::Result<Self> {
        let codec = match data.get(2) {
            _ if data.len() < 24 => return Err(invalid("short stream request")),
            Some(b'p') => Codec::Pcm,
            Some(b'f') => Codec::Flac,
            Some(b'm') => Codec::Mp3,
            #[cfg(feature = "aac")]
            Some(b'a') => Codec::Aac,
            Some(b'o') => Codec::Ogg,
            _ => return Err(invalid("the player can't play this stream's format")),
        };
        if codec != Codec::Pcm {
            return Self::compressed(codec, data, peer);
        }
        let automatic = match data[1] {
            b'0' => false,
            b'1' => true,
            _ => return Err(invalid("unsupported stream startup mode")),
        };
        let rate = match data[4] {
            b'0' => 11_025,
            b'1' => 22_050,
            b'2' => 32_000,
            b'3' => 44_100,
            b'4' => 48_000,
            b'5' => 8_000,
            b'6' => 12_000,
            b'7' => 16_000,
            b'8' => 24_000,
            _ => return Err(invalid("unsupported PCM sample rate")),
        };
        let bits = match data[3] {
            b'1' => 16,
            // Trill sends packed 24-bit samples for this size code.
            b'2' => 24,
            b'3' => 32,
            _ => return Err(invalid("unsupported PCM sample size")),
        };
        let channels = match data[5] {
            b'1' => 1,
            b'2' => 2,
            _ => return Err(invalid("unsupported channel count")),
        };
        let little_endian = match data[6] {
            b'0' => false,
            b'1' => true,
            _ => return Err(invalid("unknown PCM byte order")),
        };
        let format = Format {
            rate,
            channels,
            bits,
            little_endian,
        };
        let ip = Ipv4Addr::new(data[20], data[21], data[22], data[23]);
        if !ip.is_unspecified() && peer.ip().to_canonical() != std::net::IpAddr::V4(ip) {
            return Err(invalid("stream address differs from the configured server"));
        }
        let port = u16::from_be_bytes([data[18], data[19]]);
        let request = data[24..].to_vec();
        if !request.starts_with(b"GET /") || !request.ends_with(b"\r\n\r\n") {
            return Err(invalid("malformed PCM stream request"));
        }
        let network_threshold = (usize::from(data[7]) * 1024).div_ceil(format.frame_bytes());
        let audio_threshold = usize::from(data[12]) * rate as usize / 10;
        let max_threshold = BUFFER_BYTES / format.frame_bytes();
        let gain = fixed(data, 14).unwrap_or(0);
        let generation = std::str::from_utf8(&request).ok()
            .and_then(|r| r.split_once("&seq="))
            .and_then(|(_, tail)| tail.split(['&', ' ']).next())
            .and_then(|seq| seq.parse().ok());
        Ok(Self {
            codec,
            threshold_ms: 0,
            format,
            threshold_frames: network_threshold
                .max(audio_threshold)
                .max(rate as usize / 100)
                .min(max_threshold),
            automatic,
            gain: if gain == 0 {
                1.0
            } else {
                f64::from(gain) / 65_536.0
            },
            address: SocketAddr::new(peer.ip(), if port == 0 { 9000 } else { port }),
            request,
            generation,
        })
    }
}

impl Start {
    fn compressed(codec: Codec, data: &[u8], peer: SocketAddr) -> io::Result<Self> {
        let mut pcm = data.to_vec();
        // Parse the rest as if it were 44.1 kHz stereo PCM, then fix up.
        pcm[2..7].copy_from_slice(b"p3321");
        let mut start = Self::from_payload(&pcm, peer)?;
        start.codec = codec;
        start.format.bits = 32;
        start.format.little_endian = cfg!(target_endian = "little");
        // About as much sound as Trill's PCM start threshold gives.
        start.threshold_ms = (u32::from(data[12]) * 100).max(750);
        start.threshold_frames = start.format.rate as usize * start.threshold_ms as usize / 1000;
        Ok(start)
    }
}

pub fn fixed(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

pub fn stat(
    event: [u8; 4],
    clock: u32,
    elapsed: u32,
    echo: u32,
    received: u64,
    buffered: u32,
) -> [u8; 53] {
    let mut payload = [0; 53];
    payload[..4].copy_from_slice(&event);
    payload[7..11].copy_from_slice(&(BUFFER_BYTES as u32).to_be_bytes());
    payload[15..23].copy_from_slice(&received.to_be_bytes());
    payload[23..25].copy_from_slice(&u16::MAX.to_be_bytes());
    payload[25..29].copy_from_slice(&clock.to_be_bytes());
    payload[29..33].copy_from_slice(&(BUFFER_BYTES as u32).to_be_bytes());
    payload[33..37].copy_from_slice(&buffered.to_be_bytes());
    payload[37..41].copy_from_slice(&(elapsed / 1000).to_be_bytes());
    payload[43..47].copy_from_slice(&elapsed.to_be_bytes());
    payload[47..51].copy_from_slice(&echo.to_be_bytes());
    payload
}

pub fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_and_coalesced_frames() {
        let mut reader = FrameReader::new();
        reader.pending.extend_from_slice(b"\0\x06st");
        assert!(reader.next().unwrap().is_none());
        reader.pending.extend_from_slice(b"rmpt\0\x04vers");
        assert_eq!(reader.next().unwrap(), Some((*b"strm", b"pt".to_vec())));
        assert_eq!(reader.next().unwrap(), Some((*b"vers", vec![])));
        assert!(reader.next().unwrap().is_none());
    }

    #[test]
    fn outgoing_status_has_echo_and_cursor() {
        let packet = stat(*b"STMt", 512, 2304, 893, 1024, 48);
        assert_eq!(fixed(&packet, 25), Some(512));
        assert_eq!(fixed(&packet, 43), Some(2304));
        assert_eq!(fixed(&packet, 47), Some(893));
        let mut encoded = Vec::new();
        send(&mut encoded, b"STAT", &packet).unwrap();
        assert_eq!(&encoded[..8], b"STAT\0\0\x005");
    }
}

#[cfg(all(test, trill_fuzz))]
pub(crate) fn exercise_frames(bytes: &[u8]) {
    let parse = |chunk| {
        let mut reader = FrameReader::new();
        let mut frames = Vec::new();
        for block in bytes.chunks(chunk) {
            reader.pending.extend_from_slice(block);
            loop {
                match reader.next() {
                    Ok(Some(frame)) => frames.push(frame),
                    Ok(None) => break,
                    Err(_) => return (frames, None),
                }
            }
        }
        (frames, Some(reader.pending))
    };
    assert_eq!(parse(bytes.len().max(1)), parse(3));
}
