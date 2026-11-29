//! `sdr_net`: a server, in `rtl_tcp` and in `SDR0`, for whichever radio is
//! attached.

use std::process::ExitCode;

use sdr_net::rtl::DEFAULT_PORT;
use sdr_net::{DriverRadio, Event, Radio, Server};

const USAGE: &str = "\
sdr_net: a server for an RTL-SDR, a HackRF or a USRP, speaking rtl_tcp
and SDR0 on the one port

usage: sdr_net [options]
  -a <address>   listen address (default 127.0.0.1)
  -p <port>      listen port (default 1234)
  -u <path>      listen on a Unix socket too; its clients have authority
  -c <address>   clients from this address have authority (repeatable)
  -k <file>      clients that prove one of these Ed25519 keys have
                 authority (an authorized_keys file; the `auth` feature)
  -m <clients>   the most clients at once (default 32)
  -d <spec>      the radio: rtl:, rtl:serial=<sn>, hackrf:, uhd:<args>
                 (default: the first found)
  -f <hz>        frequency (default 100M)
  -s <sps>       sample rate (default 2.048M)
  -g <dB>        gain, as rtl_tcp counts it (default: as the radio opens)
  -P <ppm>       frequency correction
  -T             antenna-port power (bias tee) on
  -l             list the attached radios and exit
  -h             this text
Numbers take a k, M or G suffix.

Every client hears the radio; one controls it. Without -u, -c or -k that
is the client connected longest. With any of them, only a client with
authority controls, the one with the most: a proven key counts 4, the
Unix socket 2, a -c address 1, and what a client has adds up.";

struct Options {
    address: String,
    port: u16,
    unix: Option<String>,
    control_from: Vec<std::net::IpAddr>,
    keys: Option<String>,
    max_clients: Option<usize>,
    spec: String,
    freq_hz: f64,
    rate_sps: f64,
    gain_db: Option<f64>,
    ppm: Option<f64>,
    bias_tee: bool,
    list: bool,
}

/// A number as `rtl_tcp` reads one: `100M`, `2.048M`, `250k`, `1234`.
fn number(text: &str) -> Result<f64, String> {
    let (digits, scale) = match text.chars().last() {
        Some('k' | 'K') => (&text[..text.len() - 1], 1e3),
        Some('M' | 'm') => (&text[..text.len() - 1], 1e6),
        Some('G' | 'g') => (&text[..text.len() - 1], 1e9),
        _ => (text, 1.0),
    };
    match digits.parse::<f64>() {
        Ok(v) if v.is_finite() => Ok(v * scale),
        _ => Err(format!("\"{text}\" is not a number")),
    }
}

/// `Ok(None)`: help was asked for.
fn options(args: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    let mut o = Options {
        address: "127.0.0.1".into(),
        port: DEFAULT_PORT,
        unix: None,
        control_from: Vec::new(),
        keys: None,
        max_clients: None,
        spec: String::new(),
        freq_hz: 100e6,
        rate_sps: 2.048e6,
        gain_db: None,
        ppm: None,
        bias_tee: false,
        list: false,
    };
    let mut args = args;
    while let Some(flag) = args.next() {
        let mut value = || args.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "-a" => o.address = value()?,
            "-p" => {
                let v = value()?;
                o.port = v.parse().map_err(|_| format!("\"{v}\" is not a port"))?;
            }
            "-u" => o.unix = Some(value()?),
            "-c" => {
                let v = value()?;
                o.control_from.push(
                    v.parse()
                        .map_err(|_| format!("\"{v}\" is not an address"))?,
                );
            }
            "-k" => o.keys = Some(value()?),
            "-m" => {
                let v = value()?;
                let n = v.parse().ok().filter(|&n: &usize| n > 0);
                o.max_clients = Some(n.ok_or(format!("\"{v}\" is not a number of clients"))?);
            }
            "-d" => o.spec = value()?,
            "-f" => o.freq_hz = number(&value()?)?,
            "-s" => o.rate_sps = number(&value()?)?,
            "-g" => o.gain_db = Some(number(&value()?)?),
            "-P" => o.ppm = Some(number(&value()?)?),
            "-T" => o.bias_tee = true,
            "-l" => o.list = true,
            "-h" | "--help" => return Ok(None),
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(Some(o))
}

fn run(o: &Options) -> Result<(), Box<dyn std::error::Error>> {
    if o.list {
        let radios = sdr_driver::blocking::list();
        if radios.is_empty() {
            println!("no radio found");
        }
        for r in radios {
            println!("{}\t{}", r.spec, r.label);
        }
        return Ok(());
    }

    let mut radio = DriverRadio::open(&o.spec)?;
    eprintln!("radio: {}", radio.label());
    radio.set_rate(o.rate_sps)?;
    radio.set_freq(o.freq_hz)?;
    if let Some(db) = o.gain_db {
        radio.set_tuner_gain(db)?;
    }
    if let Some(ppm) = o.ppm {
        radio.set_ppm(ppm)?;
    }
    if o.bias_tee {
        radio.set_bias_tee(true)?;
    }
    eprintln!(
        "tuned to {} Hz at {} samples per second",
        o.freq_hz, o.rate_sps
    );

    let mut server = Server::bind(radio, (o.address.as_str(), o.port))?;
    eprintln!("listening on {}", server.local_addr()?);
    if let Some(path) = &o.unix {
        #[cfg(unix)]
        server.listen_unix(path)?;
        #[cfg(not(unix))]
        return Err(format!("-u {path}: no Unix sockets on this system").into());
        eprintln!("listening on {path}; its clients have authority");
    }
    if !o.control_from.is_empty() {
        eprintln!("clients from {:?} have authority", o.control_from);
        server.control_from(o.control_from.iter().copied());
    }
    if let Some(path) = &o.keys {
        #[cfg(feature = "auth")]
        {
            let keys = sdr_net::auth::authorized_keys(&std::fs::read_to_string(path)?)?;
            if keys.is_empty() {
                return Err(format!("-k {path}: no Ed25519 key in it").into());
            }
            for key in &keys {
                eprintln!("holders of {key} have authority");
            }
            server.authorized_keys(keys);
        }
        #[cfg(not(feature = "auth"))]
        return Err(format!("-k {path}: this sdr_net was built without the `auth` feature").into());
    }
    if let Some(clients) = o.max_clients {
        server.max_clients(clients);
    }
    // A full server is said to be so once a second, not once a caller.
    let mut turned_away = (std::time::Instant::now(), 0u32);
    Err(server
        .run(&mut |event| match event {
            Event::Connected {
                peer,
                protocol,
                authority,
            } => match authority {
                Some(authority) => {
                    eprintln!("{peer}: connected ({protocol:?}), with authority by {authority}")
                }
                None => eprintln!("{peer}: connected ({protocol:?})"),
            },
            Event::Authenticated(peer, authority) => {
                eprintln!("{peer}: proved its key, has authority by {authority}")
            }
            Event::Unproven(peer) => eprintln!("{peer}: its proof matches no key held here"),
            Event::Controls(peer) => eprintln!("{peer}: controls the radio"),
            Event::Uncontrolled => eprintln!("nobody controls the radio: it stays as it is set"),
            Event::Applied(peer, asked) => eprintln!("{peer}: {asked}"),
            Event::Refused(peer, asked, why) => eprintln!("{peer}: {asked} refused: {why}"),
            Event::Ignored(peer, asked) => {
                eprintln!("{peer}: {asked} ignored (it does not control the radio)")
            }
            Event::Evicted(peer) => eprintln!("{peer}: let go of, to make room"),
            Event::TurnedAway(from) => {
                turned_away.1 += 1;
                if turned_away.0.elapsed() >= std::time::Duration::from_secs(1) {
                    let from = from.map_or("the Unix socket".to_string(), |a| a.to_string());
                    eprintln!("full: {} turned away, the last from {from}", turned_away.1);
                    turned_away = (std::time::Instant::now(), 0);
                }
            }
            Event::Disconnected(peer, s) => eprintln!(
                "{peer}: gone after {} bytes ({} dropped, read too slowly)",
                s.sent_bytes, s.dropped_bytes
            ),
            Event::Idle(radio) => eprintln!(
                "idle: the radio lost {} of {} samples",
                radio.lost, radio.samples
            ),
        })
        .into())
}

fn main() -> ExitCode {
    let o = match options(std::env::args().skip(1)) {
        Ok(Some(o)) => o,
        Ok(None) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("sdr_net: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&o) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sdr_net: {e}");
            ExitCode::FAILURE
        }
    }
}
