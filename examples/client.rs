//! A client: connect over TCP or a Unix socket, say what the radio is,
//! prove a key if given one, ask what was asked for, and write samples
//! to stdout if any were.
//!
//! It speaks `SDR0`, or with `-r` plain `rtl_tcp`.
//!
//! ```sh
//! # What is there, and how it is set:
//! cargo run --features auth --example client -- radio.local:1234
//! # Set it from afar, with a key, taking no samples:
//! cargo run --features auth --example client -- -k ~/.ssh/sdr-net -f 100M -s 2.4M radio.local:1234
//! # A second of samples at the radio's own width:
//! cargo run --features auth --example client -- -n 2.4M radio.local:1234 > iq.cs8
//! ```

use std::io::{self, Read, Write};
use std::net::TcpStream;

use sdr_net::auth::SecretKey;
use sdr_net::rtl;
use sdr_net::sdr::{self, Ask, Format, Message, Request, Status};
use sdr_net::{Command, Header, Stage};

const USAGE: &str = "\
usage: client [options] <host:port | /path/to/socket>
  -k <file>      prove this private key (OpenSSH Ed25519, no passphrase)
  -f <hz>        set the frequency
  -s <sps>       set the sample rate
  -g <dB>        set the gain
  -l <stage>=<n> set a gain stage (amp, lna, mixer, vga, pga) to level n
  -n <samples>   take this many samples, to stdout (default: none)
  -F <format>    as cu8, cs8 or cs16 (default: the radio's own width)
  -r             speak rtl_tcp instead (samples are cu8; -l and -F do not apply)
Numbers take a k, M or G suffix.";

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

type Failure = Box<dyn std::error::Error>;

fn number(text: &str) -> Result<f64, String> {
    let (digits, scale) = match text.chars().last() {
        Some('k' | 'K') => (&text[..text.len() - 1], 1e3),
        Some('M' | 'm') => (&text[..text.len() - 1], 1e6),
        Some('G' | 'g') => (&text[..text.len() - 1], 1e9),
        _ => (text, 1.0),
    };
    digits
        .parse::<f64>()
        .map(|v| v * scale)
        .map_err(|_| format!("\"{text}\" is not a number"))
}

fn connect(to: &str) -> io::Result<Box<dyn Stream>> {
    #[cfg(unix)]
    if to.contains('/') {
        return Ok(Box::new(std::os::unix::net::UnixStream::connect(to)?));
    }
    Ok(Box::new(TcpStream::connect(to)?))
}

struct Options {
    key: Option<SecretKey>,
    asks: Vec<Ask>,
    samples: u64,
    format: Option<Format>,
    rtl_tcp: bool,
    to: String,
}

fn options() -> Result<Options, Failure> {
    let mut o = Options {
        key: None,
        asks: Vec::new(),
        samples: 0,
        format: None,
        rtl_tcp: false,
        to: String::new(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value\n\n{USAGE}"));
        match arg.as_str() {
            "-k" => {
                o.key = Some(SecretKey::from_openssh(
                    &std::fs::read_to_string(value()?)?,
                )?)
            }
            "-f" => o.asks.push(Ask::Freq(number(&value()?)?)),
            "-s" => o.asks.push(Ask::Rate(number(&value()?)?)),
            "-g" => o.asks.push(Ask::Gain(number(&value()?)?)),
            "-l" => {
                let v = value()?;
                let level = v
                    .split_once('=')
                    .and_then(|(stage, n)| Some((Stage::from_key(stage)?, n.parse().ok()?)))
                    .ok_or(format!("\"{v}\" is not <stage>=<level>"))?;
                o.asks.push(Ask::StageLevel(level.0, level.1));
            }
            "-n" => o.samples = number(&value()?)? as u64,
            "-F" => {
                o.format = Some(match value()?.as_str() {
                    "cu8" => Format::Cu8,
                    "cs8" => Format::Cs8,
                    "cs16" => Format::Cs16,
                    other => return Err(format!("\"{other}\" is not cu8, cs8 or cs16").into()),
                })
            }
            "-r" => o.rtl_tcp = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option {flag}\n\n{USAGE}").into());
            }
            _ => o.to = arg,
        }
    }
    if o.to.is_empty() {
        return Err(USAGE.into());
    }
    Ok(o)
}

/// What the server says of the radio and of this client, for a person.
fn show(message: &Message) {
    match message {
        Message::Radio(info) => {
            eprintln!(
                "{:?}: {} ({} bits; {}–{} Hz; {}–{} samples per second)",
                info.kind,
                info.label,
                info.native_bits,
                info.freq_range_hz.0,
                info.freq_range_hz.1,
                info.rate_range_sps.0,
                info.rate_range_sps.1
            );
            for s in &info.stages {
                let top = s.levels_db.last().copied().unwrap_or(0.0);
                eprintln!(
                    "  {}: {} levels, to {top} dB",
                    s.stage.key(),
                    s.levels_db.len()
                );
            }
        }
        Message::State(state) => {
            let levels: Vec<String> = state
                .levels
                .iter()
                .map(|(stage, level)| format!("{} {level}", stage.key()))
                .collect();
            eprintln!(
                "set: {} Hz, {} samples per second, {} dB ({})",
                state.freq_hz,
                state.rate_sps,
                state.gain_db,
                levels.join(", ")
            );
        }
        Message::Control { points, controls } => eprintln!(
            "authority: {points} points; {}",
            if *controls {
                "in control"
            } else {
                "not in control"
            }
        ),
        _ => {}
    }
}

/// `SDR0`: hear what the radio is, prove a key, ask, hear the answers,
/// take samples.
fn sdr(o: &Options, server: &mut dyn Stream) -> Result<(), Failure> {
    const PROOF: u32 = u32::MAX;
    sdr::hello(server)?;

    // The greeting ends with this client's standing; a server that holds
    // keys sends a challenge before it.
    let mut challenge = None;
    loop {
        match sdr::read_message(server)? {
            Message::Challenge(asked) => challenge = Some(asked),
            standing @ Message::Control { .. } => break show(&standing),
            other => show(&other),
        }
    }
    match (&o.key, challenge) {
        (Some(key), Some(challenge)) => {
            let ask = Ask::Prove(key.sign(&challenge));
            server.write_all(&Request { id: PROOF, ask }.to_bytes())?;
            loop {
                match sdr::read_message(server)? {
                    Message::Reply {
                        id: PROOF,
                        status,
                        message,
                    } => match status {
                        Status::Done => break eprintln!("key proved"),
                        _ => break eprintln!("key not proved: {message}"),
                    },
                    other => show(&other),
                }
            }
        }
        (Some(_), None) => eprintln!("the server sent no challenge: it holds no keys"),
        (None, Some(_)) => eprintln!("the server takes keys; none given (-k)"),
        (None, None) => {}
    }

    let mut asks: Vec<Ask> = Vec::new();
    asks.extend(o.format.map(Ask::Format));
    asks.extend(&o.asks);
    if o.samples > 0 {
        asks.push(Ask::Stream(true));
    }
    for (id, &ask) in asks.iter().enumerate() {
        server.write_all(&Request { id: id as u32, ask }.to_bytes())?;
    }

    let (mut answered, mut taken, mut next) = (0, 0u64, None::<u64>);
    let mut out = io::stdout().lock();
    while answered < asks.len() || taken < o.samples {
        match sdr::read_message(server)? {
            Message::Reply {
                id,
                status,
                message,
            } => {
                answered += 1;
                let ask = asks.get(id as usize);
                match status {
                    Status::Done => eprintln!("{ask:?}: done"),
                    Status::Refused => eprintln!("{ask:?}: refused: {message}"),
                    Status::NotInControl => eprintln!("{ask:?}: not in control"),
                }
            }
            Message::Samples {
                index,
                format,
                data,
            } => {
                if let Some(expected) = next.filter(|&e| e != index) {
                    eprintln!("{} samples missed", index.saturating_sub(expected));
                }
                let got = (data.len() / format.bytes_per_sample()) as u64;
                next = Some(index.saturating_add(got));
                let keep = got.min(o.samples.saturating_sub(taken));
                out.write_all(&data[..keep as usize * format.bytes_per_sample()])?;
                taken += keep;
            }
            other => show(&other),
        }
    }
    Ok(())
}

/// `rtl_tcp`: the header, a proof in spare commands, commands, samples.
fn rtl_tcp(o: &Options, server: &mut dyn Stream) -> Result<(), Failure> {
    let mut header = [0u8; Header::LEN];
    server.read_exact(&mut header)?;
    eprintln!(
        "{:?}",
        Header::parse(header).ok_or("not an rtl_tcp server")?
    );

    // A server holding keys sends a challenge next; from any other these
    // bytes are already samples.
    let mut limit = o.samples * 2;
    let mut next = [0u8; rtl::CHALLENGE_LEN];
    server.read_exact(&mut next)?;
    let mut out = io::stdout().lock();
    match (rtl::parse_challenge(next), &o.key) {
        (Some(challenge), Some(key)) => {
            for command in key.answer(&challenge) {
                server.write_all(&command.to_bytes())?;
            }
            eprintln!("answered the server's challenge");
        }
        (Some(_), None) => eprintln!("the server takes keys; none given (-k)"),
        (None, _) => {
            if o.key.is_some() {
                eprintln!("the server sent no challenge: it holds no keys");
            }
            let keep = limit.min(next.len() as u64);
            out.write_all(&next[..keep as usize])?;
            limit -= keep;
        }
    }
    for ask in &o.asks {
        let command = match *ask {
            Ask::Freq(hz) => Command::SetFreq(hz as u32),
            Ask::Rate(sps) => Command::SetSampleRate(sps as u32),
            Ask::Gain(db) => Command::SetGain((db * 10.0) as i32),
            _ => continue,
        };
        server.write_all(&command.to_bytes())?;
    }
    io::copy(&mut server.take(limit), &mut out)?;
    Ok(())
}

fn main() -> Result<(), Failure> {
    let o = options()?;
    let mut server = connect(&o.to)?;
    match o.rtl_tcp {
        true => rtl_tcp(&o, &mut *server),
        false => sdr(&o, &mut *server),
    }
}
