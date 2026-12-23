// SPDX-License-Identifier: Apache-2.0
#[cfg(all(target_os = "linux", feature = "alsa"))]
mod alsa;
#[cfg(all(target_os = "linux", feature = "pulse"))]
mod pulse;

use std::env;
use std::fs;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use trill_slimproto_player::{Config, Format, Output};

const USAGE: &str = "Usage: slimproto-player [SERVER[:PORT]] [-m MAC | --id-file FILE] [-n NAME] [--power-command PROGRAM] [--pulse [SINK] | --alsa DEVICE | --clock]";
const SLIMPROTO_PORT: u16 = 3483;

#[derive(Default)]
enum OutputMode {
    #[default]
    Desktop,
    #[cfg(all(target_os = "linux", feature = "pulse"))]
    Pulse(Option<String>),
    #[cfg(all(target_os = "linux", feature = "alsa"))]
    Alsa(String),
    Clock,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args == ["--find-servers"] {
        return find_servers();
    }
    if args == ["--help"] || args == ["-h"] {
        println!(
            "{USAGE}\n\n  -s, --server SERVER   IP address or hostname (default port {SLIMPROTO_PORT}); without one, the\n                        first Trill server that answers on the local network\n  -m, --mac MAC        Player identity (defaults to a network interface MAC)\n      --id-file FILE   Keep the player identity in FILE, made up the first time\n  -n, --name NAME      Player name (defaults to the system hostname)\n      --find-servers   List the Trill servers answering on the local network (address, tab, name) and exit\n      --power-command PROGRAM\n                       Run PROGRAM with `on` or `off` when the player is switched on or off\n                       in Trill (once at the start, then on each change), e.g. to switch an amplifier"
        );
        return Ok(());
    }
    let mut arguments = args.iter().map(String::as_str).peekable();
    let mut positional = Vec::new();
    let mut server = None;
    let mut mac = None;
    let mut name = None;
    let mut id_file = None;
    let mut power_command = None;
    let mut output = None;
    while let Some(argument) = arguments.next() {
        let field = match argument {
            "-s" | "--server" => &mut server,
            "-m" | "--mac" => &mut mac,
            "-n" | "--name" => &mut name,
            "--id-file" => &mut id_file,
            "--power-command" => &mut power_command,
            _ => {
                let mode = match argument {
                    "--clock" => OutputMode::Clock,
                    #[cfg(all(target_os = "linux", feature = "pulse"))]
                    "--pulse" => {
                        let sink = arguments
                            .next_if(|value| !value.starts_with('-'))
                            .map(str::to_owned);
                        OutputMode::Pulse(sink)
                    }
                    #[cfg(all(target_os = "linux", feature = "alsa"))]
                    "--alsa" => {
                        OutputMode::Alsa(option_value(&mut arguments, argument)?.to_owned())
                    }
                    _ if argument.starts_with('-') => {
                        return Err(invalid_argument(format!("Unknown option: {argument}")));
                    }
                    _ => {
                        positional.push(argument);
                        continue;
                    }
                };
                if output.replace(mode).is_some() {
                    return Err(invalid_argument("Choose one audio output"));
                }
                continue;
            }
        };
        if field
            .replace(option_value(&mut arguments, argument)?)
            .is_some()
        {
            return Err(invalid_argument(format!("Repeated option: {argument}")));
        }
    }

    let positional = positional.as_slice();
    let (server, legacy) = match (server, positional) {
        (Some(server), []) => (Some(server), &[][..]),
        (None, []) => (None, &[][..]),
        (None, [server, legacy @ ..]) => (Some(*server), legacy),
        _ => return Err(invalid_argument(USAGE)),
    };
    let (mac, name) = match legacy {
        [] => (mac, name),
        [old_mac] if mac.is_none() => (Some(*old_mac), name),
        [old_mac, old_name] if mac.is_none() && name.is_none() => (Some(*old_mac), Some(*old_name)),
        _ => return Err(invalid_argument(USAGE)),
    };
    let server = match server {
        Some(server) => resolve_server(server)?,
        None => discover()?,
    };
    let address = match (mac, id_file) {
        (Some(mac), _) => parse_mac(mac)?,
        (None, Some(file)) => kept_mac(file)?,
        (None, None) => default_mac()?,
    };
    let config = Config {
        server,
        address,
        name: name.map_or_else(default_name, str::to_owned),
        local_volume: false,
        host_volume: false,
    };
    let stop = AtomicBool::new(false);
    let power = power_command.map(PowerCommand::new);
    match output.unwrap_or_default() {
        OutputMode::Clock => play(&config, ClockOutput::new(), power, &stop),
        #[cfg(all(target_os = "linux", feature = "alsa"))]
        OutputMode::Alsa(device) => play(&config, alsa::Device::new(&device)?, power, &stop),
        #[cfg(all(target_os = "linux", feature = "pulse"))]
        OutputMode::Desktop | OutputMode::Pulse(None) => {
            play(&config, pulse::Device::new(None, &config.name)?, power, &stop)
        }
        #[cfg(all(target_os = "linux", feature = "pulse"))]
        OutputMode::Pulse(Some(sink)) => {
            play(&config, pulse::Device::new(Some(&sink), &config.name)?, power, &stop)
        }
        #[cfg(not(all(target_os = "linux", feature = "pulse")))]
        OutputMode::Desktop => Err(invalid_argument(
            "Choose an audio output. This build omits PulseAudio.",
        )),
    }
}

fn play(config: &Config, output: impl Output, power: Option<PowerCommand>, stop: &AtomicBool) -> io::Result<()> {
    trill_slimproto_player::play(config, &mut Powered { output, power }, stop)
}

/// Runs `--power-command` with `on` or `off`, one at a time and in order, off
/// the audio thread (switching an amplifier can take a while).
struct PowerCommand(std::sync::mpsc::Sender<bool>);

impl PowerCommand {
    fn new(program: &str) -> Self {
        let program = program.to_owned();
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        std::thread::spawn(move || {
            while let Ok(mut on) = rx.recv() {
                // Only the latest of a burst of changes matters.
                while let Ok(next) = rx.try_recv() {
                    on = next;
                }
                let state = if on { "on" } else { "off" };
                match std::process::Command::new(&program).arg(state).stdin(std::process::Stdio::null()).status() {
                    Ok(status) if status.success() => eprintln!("Power {state}: ran {program}"),
                    Ok(status) => eprintln!("Power {state}: {program} failed ({status})"),
                    Err(error) => eprintln!("Power {state}: can't run {program}: {error}"),
                }
            }
        });
        Self(tx)
    }
}

/// An audio output that also tells a [`PowerCommand`] about power changes.
struct Powered<O> {
    output: O,
    power: Option<PowerCommand>,
}

impl<O: Output> Output for Powered<O> {
    fn configure(&mut self, format: Format) -> io::Result<()> {
        self.output.configure(format)
    }
    fn write(&mut self, samples: &[i32]) -> io::Result<usize> {
        self.output.write(samples)
    }
    fn queued_frames(&mut self) -> io::Result<usize> {
        self.output.queued_frames()
    }
    fn writable_frames(&mut self, format: Format, queued: usize) -> io::Result<usize> {
        self.output.writable_frames(format, queued)
    }
    fn finish(&mut self) -> io::Result<()> {
        self.output.finish()
    }

    fn clear(&mut self) -> io::Result<()> {
        self.output.clear()
    }
    fn pause(&mut self, paused: bool) -> io::Result<()> {
        self.output.pause(paused)
    }
    fn power(&mut self, on: bool) {
        self.output.power(on);
        if let Some(command) = &self.power {
            let _ = command.0.send(on);
        }
    }
    fn volume(&mut self, gain: [f64; 2]) -> io::Result<bool> {
        self.output.volume(gain)
    }
}

/// Ask the local network for Trill servers for two seconds and print each
/// that answers, as `address<TAB>name`.
fn find_servers() -> io::Result<()> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0")?;
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    let request = b"eIPAD\0NAME\0JSON\0";
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut found: Vec<IpAddr> = Vec::new();
    let mut asked = 0;
    while Instant::now() < deadline {
        if asked < 3 {
            socket.send_to(request, ("255.255.255.255", SLIMPROTO_PORT))?;
            asked += 1;
        }
        let mut buffer = [0u8; 1500];
        let Ok((n, from)) = socket.recv_from(&mut buffer) else { continue };
        if buffer.first() != Some(&b'E') {
            continue;
        }
        let (address, name) = parse_answer(&buffer[1..n], from.ip());
        if !found.contains(&address) {
            found.push(address);
            println!("{address}\t{}", name.replace(['\t', '\n', '\r'], " "));
        }
    }
    Ok(())
}

/// A discovery answer's address (IPAD, else the sender) and NAME.
fn parse_answer(reply: &[u8], from: IpAddr) -> (IpAddr, String) {
    let mut address = from;
    let mut name = String::new();
    let mut i = 0;
    while i + 5 <= reply.len() {
        let length = reply[i + 4] as usize;
        let value = reply.get(i + 5..i + 5 + length).unwrap_or_default();
        match &reply[i..i + 4] {
            b"IPAD" => if let Some(ip) = std::str::from_utf8(value).ok().and_then(|v| v.parse::<IpAddr>().ok()) { address = ip },
            b"NAME" => name = String::from_utf8_lossy(value).into_owned(),
            _ => {}
        }
        i += 5 + length;
    }
    (address, name)
}

/// Find a Trill server on the local network (SlimProto discovery), retrying
/// until one answers.
fn discover() -> io::Result<SocketAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0")?;
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    let request = b"eIPAD\0NAME\0JSON\0";
    let mut announced = false;
    loop {
        socket.send_to(request, ("255.255.255.255", SLIMPROTO_PORT))?;
        let mut buffer = [0u8; 1500];
        if let Ok((n, from)) = socket.recv_from(&mut buffer)
            && buffer.first() == Some(&b'E')
        {
            let (address, name) = parse_answer(&buffer[1..n], from.ip());
            eprintln!("Found {} at {address}", if name.is_empty() { "a server" } else { &name });
            return Ok(SocketAddr::new(address, SLIMPROTO_PORT));
        }
        if !announced {
            eprintln!("Looking for a Trill server on the local network…");
            announced = true;
        }
    }
}

/// The identity kept in `file`; made up (locally administered) and saved the
/// first time, so each person's player stays the same player.
fn kept_mac(file: &str) -> io::Result<[u8; 6]> {
    if let Ok(saved) = fs::read_to_string(file) {
        return parse_mac(saved.trim());
    }
    let mut bytes = [0u8; 6];
    fs::File::open("/dev/urandom").and_then(|mut f| io::Read::read_exact(&mut f, &mut bytes))?;
    bytes[0] = (bytes[0] & 0xfc) | 0x02;
    let text = bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":");
    if let Some(dir) = std::path::Path::new(file).parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(file, format!("{text}\n"))?;
    Ok(bytes)
}

fn invalid_argument(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn option_value<'a>(
    args: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>,
    option: &str,
) -> io::Result<&'a str> {
    args.next_if(|value| !value.starts_with('-'))
        .ok_or_else(|| invalid_argument(format!("{option} needs a value")))
}

fn parse_mac(mac: &str) -> io::Result<[u8; 6]> {
    let octets = mac
        .split(':')
        .map(|s| u8::from_str_radix(s, 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid_argument("MAC must have six hexadecimal octets"))?;
    let address: [u8; 6] = octets
        .try_into()
        .map_err(|_| invalid_argument("MAC must have six hexadecimal octets"))?;
    if address == [0; 6] || address[0] & 1 != 0 {
        return Err(invalid_argument("Use a unique unicast MAC"));
    }
    Ok(address)
}

fn default_mac() -> io::Result<[u8; 6]> {
    let interfaces = fs::read_dir("/sys/class/net").into_iter().flatten();
    interfaces
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let address = parse_mac(fs::read_to_string(path.join("address")).ok()?.trim()).ok()?;
            // Prefer physical interfaces and permanent addresses. Interface
            // order breaks ties without following changes to the network route.
            let virtual_device = !path.join("device").exists();
            let permanent = fs::read_to_string(path.join("addr_assign_type"))
                .is_ok_and(|kind| kind.trim() == "0");
            let index = fs::read_to_string(path.join("ifindex"))
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()?;
            Some(((virtual_device, !permanent, index), address))
        })
        .min_by_key(|&(priority, _)| priority)
        .map(|(_, address)| address)
        .ok_or_else(|| io::Error::other("No usable network MAC found. Set one with -m MAC."))
}

fn default_name() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|hostname| hostname.trim().to_owned())
        .filter(|hostname| {
            !hostname.is_empty() && hostname.len() <= 63 && !hostname.chars().any(char::is_control)
        })
        .unwrap_or_else(|| "Trill Player".to_owned())
}

fn resolve_server(server: &str) -> io::Result<SocketAddr> {
    if let Ok(address) = server.parse::<SocketAddr>() {
        return Ok(address);
    }
    if let Ok(ip) = server.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, SLIMPROTO_PORT));
    }
    // Trill's SlimProto media address is IPv4 when explicitly supplied.
    let mut addresses = if server.contains(':') {
        server.to_socket_addrs()
    } else {
        (server, SLIMPROTO_PORT).to_socket_addrs()
    }
    .map_err(|error| io::Error::new(error.kind(), format!("Cannot resolve {server}: {error}")))?;
    let first = addresses.next();
    first
        .filter(SocketAddr::is_ipv4)
        .or_else(|| addresses.find(SocketAddr::is_ipv4))
        .or(first)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("No address for {server}")))
}

struct ClockOutput {
    rate: u32,
    channels: usize,
    deadline: Instant,
}

impl ClockOutput {
    fn new() -> Self {
        Self {
            rate: 1,
            channels: 1,
            deadline: Instant::now(),
        }
    }
}

impl Output for ClockOutput {
    fn configure(&mut self, format: Format) -> io::Result<()> {
        self.rate = format.rate;
        self.channels = usize::from(format.channels);
        self.clear()
    }

    fn write(&mut self, samples: &[i32]) -> io::Result<usize> {
        let frames = samples.len() / self.channels;
        self.deadline = self.deadline.max(Instant::now())
            + Duration::from_secs_f64(frames as f64 / f64::from(self.rate));
        Ok(frames)
    }

    fn queued_frames(&mut self) -> io::Result<usize> {
        let duration = self.deadline.saturating_duration_since(Instant::now());
        Ok((duration.as_nanos() * u128::from(self.rate)).div_ceil(1_000_000_000) as usize)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.deadline = Instant::now();
        Ok(())
    }
}
