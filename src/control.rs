// SPDX-License-Identifier: LGPL-2.1-only
use crate::{Config, Route, wire::{self, FrameReader}};
use std::collections::VecDeque;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

struct PendingConnect {
    generation: u64,
    result: Receiver<io::Result<TcpStream>>,
}

pub(crate) struct Link {
    socket: Option<TcpStream>,
    reader: FrameReader,
    generation: u64,
    last_received: Instant,
    next_connect: Instant,
    connecting: Option<PendingConnect>,
    pub(crate) extended: bool,
    ready: bool,
    serial: u32,
    sent: u32,
    pending: VecDeque<(u32, [u8; 53])>,
}

impl Link {
    pub(crate) fn open(route: &Route, config: &Config, session: u64) -> io::Result<Self> {
        let (address, generation) = route.current();
        let address = address.ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no route to Trill"))?;
        let socket = connect(address, config, session, None)?;
        let now = Instant::now();
        Ok(Self {
            socket: Some(socket), reader: FrameReader::new(), generation,
            last_received: now, next_connect: now, connecting: None,
            extended: false, ready: true, serial: 0, sent: 0, pending: VecDeque::new(),
        })
    }

    pub(crate) fn online(&self) -> bool {
        self.socket.is_some() && self.ready
    }

    pub(crate) fn peer(&self) -> io::Result<SocketAddr> {
        self.socket.as_ref().ok_or(io::ErrorKind::NotConnected)?.peer_addr()
    }

    /// Return whether a new route or a lost socket interrupted the link.
    pub(crate) fn poll(&mut self, route: &Route, config: &Config, session: u64, seq: Option<u32>) -> io::Result<bool> {
        let (address, generation) = route.current();
        let changed = self.generation != generation;
        if changed {
            self.generation = generation;
            self.socket = None;
            self.next_connect = Instant::now();
        }
        if let Some(socket) = self.socket.as_mut() {
            if self.last_received.elapsed() < Duration::from_secs(12) && self.reader.receive(socket).is_ok() {
                return Ok(false);
            }
            self.socket = None;
            return Ok(true);
        }
        if !self.extended {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "SlimProto control connection lost"));
        }
        if let Some(pending) = &self.connecting {
            match pending.result.try_recv() {
                Ok(Ok(socket)) if pending.generation == generation => {
                    self.socket = Some(socket);
                    self.reader = FrameReader::new();
                    self.last_received = Instant::now();
                    self.ready = false;
                    self.sent = 0;
                }
                Err(TryRecvError::Empty) => return Ok(changed),
                _ => {}
            }
            self.connecting = None;
        }
        if self.socket.is_none() && let Some(address) = address && Instant::now() >= self.next_connect {
            self.next_connect = Instant::now() + Duration::from_secs(1);
            let (send, result) = mpsc::channel();
            let config = config.clone();
            thread::Builder::new().name("Trill control reconnect".into()).spawn(move || {
                let _ = send.send(connect(address, &config, session, seq));
            })?;
            self.connecting = Some(PendingConnect { generation, result });
        }
        Ok(changed)
    }

    pub(crate) fn message(&mut self) -> io::Result<Option<([u8; 4], Vec<u8>)>> {
        if self.socket.is_none() {
            return Ok(None);
        }
        let result = self.reader.next()?;
        if result.is_some() {
            self.last_received = Instant::now();
        }
        Ok(result)
    }

    pub(crate) fn handshake(&mut self) {
        self.extended = true;
        self.ready = true;
        self.flush_events();
    }

    pub(crate) fn acknowledge(&mut self, serial: u32) {
        while self.pending.front().is_some_and(|(id, _)| *id <= serial) {
            self.pending.pop_front();
        }
    }

    pub(crate) fn discard_events(&mut self) {
        self.pending.clear();
    }

    pub(crate) fn status(&mut self, status: [u8; 53]) {
        if self.extended && matches!(&status[..4], b"STMs" | b"STMd" | b"STMu" | b"STMn") {
            self.serial += 1;
            self.pending.push_back((self.serial, status));
            self.flush_events();
        } else if self.online() {
            self.send(b"STAT", &status);
        }
    }

    fn flush_events(&mut self) {
        while self.online() {
            let Some((serial, packet)) = self.pending.iter().find(|(serial, _)| *serial > self.sent) else { break };
            let mut frame = [0; 57];
            frame[..4].copy_from_slice(&serial.to_be_bytes());
            frame[4..].copy_from_slice(packet);
            self.sent = *serial;
            self.send(b"NSTA", &frame);
        }
    }

    pub(crate) fn send(&mut self, command: &[u8; 4], payload: &[u8]) {
        if let Some(socket) = self.socket.as_mut() && wire::send(socket, command, payload).is_err() {
            self.socket = None;
        }
    }
}

fn connect(address: SocketAddr, config: &Config, session: u64, seq: Option<u32>) -> io::Result<TcpStream> {
    let mut socket = TcpStream::connect_timeout(&address, Duration::from_secs(1))?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(Duration::from_millis(2)))?;
    // Status traffic can wait through TCP stalls. A failed write drops the
    // connection, so allow longer than a busy host's scheduling delay; the
    // output device holds half a second or more, so the wait can't starve it.
    socket.set_write_timeout(Some(Duration::from_millis(250)))?;
    wire::send(&mut socket, b"HELO", &wire::hello(config.address, config.local_volume, session, seq))?;
    Ok(socket)
}
