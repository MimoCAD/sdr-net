# sdr-net

A network server for SDR receivers. It serves one radio — an RTL-SDR, a
HackRF or a USRP B2xx — to many clients at once, on one port, in
two protocols:

- **`rtl_tcp`**, for the programs that already speak it, such as Gqrx.
  Whatever radio is attached is presented as an
  RTL-SDR.
- **`SDR0`**, a framed protocol that describes the radio as what it is,
  answers every request, reports every change, and carries samples at the
  radio's own width.

All clients receive the same samples. One controls the radio, and the
server can be told whose it is to control.

The wire formats are specified in [PROTOCOL.md](PROTOCOL.md).

- [Why use sdr_net?](#why-use-sdr_net)
- [Quick start](#quick-start)
- [The server](#the-server)
- [Clients and control](#clients-and-control)
- [Authority](#authority)
- [What each radio supports](#what-each-radio-supports)
- [The example client](#the-example-client)
- [The library](#the-library)
- [Features](#features)
- [Status](#status)
- [License](#license)

## Why use sdr_net?

Over plain `rtl_tcp`, the gains fall into two groups: things every client
gets, and things only an `SDR0` client gets. The second group is only as
valuable as the clients written for it, because no existing program
speaks `SDR0`.

**What every client gets, including stock `rtl_tcp` programs**

- **Any radio behind `rtl_tcp`.** Gqrx can use a HackRF or USRP
  as if it were an RTL-SDR.
- **Many clients at once.** Stock `rtl_tcp` serves one; here up to 32 by
  default receive the same samples, and a slow or abusive one costs only
  itself.
- **A defined owner.** With authority configured, your client gets control
  back after a dropped connection, and others can listen without being
  able to retune.

**What only an `SDR0` client gets**

- **The radio as it really is:** its kind, ranges, and each gain stage
  with every level in dB, instead of a fake R820T with 29 steps.
- **Answers.** Every request is confirmed or refused with the driver's
  reason; `rtl_tcp` clients are never told when a command fails.
- **Knowledge of changes.** Every client is told the new state whenever
  anyone changes it, including the frequency the tuner actually landed
  on.
- **Full sample width.** A USRP's 16-bit samples arrive whole in `cs16`;
  `rtl_tcp` cuts everything to the top 8 bits, which for a USRP can leave
  a signal as little as one bit ([below](#what-each-radio-supports)).
- **Loss accounting.** Samples are numbered, so a client knows exactly how
  many it missed.
- **Control without a stream.** An operator can reconfigure remotely
  without pulling megabytes per second.
- **Per-stage gain and filter bandwidth**, which `rtl_tcp` cannot express
  for a HackRF or USRP.
- **Room to grow.** Unknown frames are skipped by length, so new messages
  don't break old clients.

**What it costs and what isn't proven**

- **A 200 ms delay** before the header for stock clients that connect
  silently.
- **More code to maintain:** about 3,800 lines of source across two
  protocols, plus two new dependencies if you enable `auth`.
- **Some of it is still unproven.** All three radios have been served in
  both protocols, to Gqrx, across a network in both directions, and from
  Linux ([Status](#status)), but with no stock client other than Gqrx.
- **Authentication covers only the start of a connection**
  ([PROTOCOL.md](PROTOCOL.md#5-security)).

So the immediate, usable gain is multi-client serving, authority, and any
radio behind `rtl_tcp`. `SDR0` is the foundation for clients of your own,
and on a HackRF or a USRP it is already the better way to hear the radio.

## Quick start

```sh
cargo install sdr-net
sdr_net                             # the first radio found, on 127.0.0.1:1234
```

Then point a client at `127.0.0.1:1234`. In Gqrx the device string is
`rtl_tcp=127.0.0.1:1234`.

To see the radio through `SDR0`:

```sh
cargo run --release --features auth --example client -- 127.0.0.1:1234
```

```text
RtlSdr: MimoSDR serial Nano (8 bits; 42000000–1700000000 Hz; 905000–2880000 samples per second)
  lna: 16 levels, to 36 dB
  mixer: 16 levels, to 17 dB
  vga: 16 levels, to 55 dB
set: 100000006.48498535 Hz, 2048000 samples per second, 61 dB (lna 8, mixer 8, vga 8)
authority: 0 points; in control
```

## The server

```text
sdr_net [options]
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
```

```sh
sdr_net -l                                    # what is attached, as -d takes it
sdr_net -d rtl:serial=00000001 -f 162.55M -s 1.024M -g 40
sdr_net -d hackrf: -s 8M -a 0.0.0.0           # a HackRF, for the whole network
sdr_net -a 0.0.0.0 -u /run/sdr_net.sock -c 192.168.1.20 -k authorized_keys
```

`cargo install sdr-net` installs the server as the command `sdr_net`,
named as `rtl_tcp` is. (The crate is `sdr-net`; in Rust code it is
`sdr_net`.)

Things to know:

- **The log** goes to stderr: each client's arrival, protocol and
  departure, every request as it is applied, refused or ignored, and the
  samples the radio lost.
- **The radio runs only while someone wants samples.** An `rtl_tcp` client
  always does; an `SDR0` client says when. The radio stays open, with its
  settings, in between.
- **A radio that fails ends the server** with exit status 1 (an unplugged
  dongle, for instance). Run it under a supervisor if it should restart.
- **`-a 0.0.0.0` lets anyone who can reach the port listen.** Nothing is
  encrypted. Authority decides only who controls.

## Clients and control

**Which protocol a client gets** depends on how it opens the connection:

- It sends a hello — the three bytes `SDR` and a version byte — and is
  served in `SDR0`.
- It sends anything else, or nothing, and is served in `rtl_tcp`. A stock
  client that sends a command on connecting is served at once; one that
  waits silently gets its header after 200 ms.
- It opens with anything that is neither — an HTTP request, a TLS
  handshake, stray bytes — and is closed without an answer. An `rtl_tcp`
  client's first command must be one `rtl_tcp` has.

**Every client hears the same samples; one controls the radio.**

- Requests from the controlling client are carried out. Requests of the
  radio from anyone else are dropped. An `SDR0` client is told so; an
  `rtl_tcp` client cannot be, because that protocol has no replies.
- With no authority configured, the client connected longest controls.
  When it leaves, the next-longest takes over.
- With any authority configured, only clients with authority can control
  ([below](#authority)).

**A slow or abusive client costs only itself.**

- **One that reads too slowly** loses samples of its own: each client has
  its own queue (about 16 MiB), and what does not fit is dropped for that
  client alone. An `SDR0` client can see exactly how many it lost,
  because its samples are numbered. One that reads nothing at all, not
  even its replies, is disconnected.
- **One that asks too fast** is read more slowly. A client may send a
  burst of 64 requests (the settings a program sends on connecting, a
  dial being dragged) and is then seen to at 200 a second; the rest wait
  in its own connection. Nothing it sends is lost, and however much it
  sends, the radio and the other clients are not held up.

**There is room for 32 clients** (`-m` changes it), and three of those
places are kept for clients with [authority](#authority), so that filling
the server does not lock its owner out.

- A newcomer without authority, finding the other places taken, gets the
  place of a client that has neither asked anything nor taken any data
  for 10 seconds, if there is one. Otherwise it is turned away.
- A newcomer with authority always gets a place. If the server is
  completely full, it takes the place of the idlest client that has no
  more authority than it has.
- With keys configured, a newcomer that finds only kept places free is
  let into one for 3 seconds, to prove a key in.
- A listener that is reading its samples is never idle, and is never
  put out for a newcomer without authority.

**What `rtl_tcp` clients cannot know.** A refused command changes nothing
and is reported only in the server's log. If a client asks for a rate the
radio cannot make, the stream continues at the old rate while the client
believes otherwise. This is a limit of `rtl_tcp`, and the main reason
`SDR0` exists.

## Authority

By default, control goes to whoever has been connected longest. So if the
client the radio belongs to loses its connection, it returns to find
someone else in control. Authority fixes that.

Set any of `-u`, `-c` or `-k` and two things change:

- **Only a client with authority can control.** Everyone else only
  listens. A client without authority that connects to an idle server
  hears the radio as it was last set.
- **More authority takes control from less**, the moment it connects or
  proves its key. Between equals, the client that connected last has
  control. That is what gets you the radio back after a dropped
  connection: the server may go on believing in the lost connection for
  minutes, and the new one outranks it by being newer. (It also means two
  clients with the same key take the controls from each other by
  reconnecting.)

Setting any of the three restricts control even if what you set is empty.
A key file with no Ed25519 key in it, or an empty list of addresses, is a
server that nobody controls, not one that anybody does.

Authority is counted in points, which add up:

| Points | For | Option |
|---|---|---|
| 4 | proving an Ed25519 key | `-k` |
| 2 | connecting over the Unix socket | `-u` |
| 1 | connecting from a trusted address | `-c` |

| Total | A client that |
|---|---|
| 6 | came over the Unix socket and proved a key |
| 5 | came from a trusted address and proved a key |
| 4 | proved a key, from any other address |
| 2 | came over the Unix socket |
| 1 | came from a trusted address |

So an operator connecting from their own machine with their key (5)
takes control from a program on the server's own Unix socket (2), and can
reconfigure the radio remotely.

### The Unix socket (`-u <path>`)

The server listens there as well as on TCP. Who may connect is decided by
the socket file's permissions, which the umask sets (normally the user
the server runs as; `chmod` the file to widen it). A server that is
killed leaves the file behind, and the next one replaces it.

### A trusted address (`-c <address>`)

Every TCP client from that address has authority. This is the option that
works with stock `rtl_tcp` programs: with `-c 192.168.1.20`, Gqrx on that
machine has control whenever it is connected. An address is not proof of
who is using it, so use this only on a network you trust.

### An Ed25519 key (`-k <file>`)

Needs the `auth` feature. The client proves it holds a private key whose
public half the server was given. Keys are ordinary OpenSSH files:

```sh
ssh-keygen -t ed25519 -N "" -f ~/.ssh/sdr-net       # a key for this, with no passphrase
cat ~/.ssh/sdr-net.pub >> authorized_keys           # on the server
cargo install sdr-net --features auth                # the server, with key support
sdr_net -a 0.0.0.0 -k authorized_keys
```

- The `authorized_keys` file is one public key per line. Blank lines,
  `#` comments and keys of other types are skipped.
- Options before a key (`from=`, `command=` and the like) are ignored.
  To limit where a key may be used from, use `-c` as well.
- Private keys protected by a passphrase are not supported. Make a
  dedicated key as above.
- Stock programs cannot prove a key. Use a client built on this crate,
  such as the [example client](#the-example-client).

A proven key authenticates the start of a connection. What follows is
neither signed nor encrypted, so on a network you do not trust, use a
tunnel (SSH, WireGuard). [PROTOCOL.md](PROTOCOL.md#5-security) has the
details.

## What each radio supports

| | RTL-SDR | HackRF | USRP B2xx |
|---|---|---|---|
| frequency, sample rate | yes | yes (1–20 Msps) | yes |
| overall gain (`SDR0`) | LNA + mixer + VGA, 0–109 dB | LNA + VGA, 0–102 dB | 0–76 dB |
| per-stage gain (`SDR0`) | LNA, mixer, VGA: 16 levels each | amp (off/on), LNA (6 levels), VGA (32 levels) | PGA |
| gain (`rtl_tcp`) | librtlsdr's scale and its 29-step R820T table | the driver's dB; 29 even steps | the driver's dB; 29 even steps |
| tuner AGC, digital AGC | yes | no | no |
| frequency correction (ppm) | yes, tuning and rate | tuning only | tuning only |
| filter bandwidth (`SDR0`) | IF filter | baseband filter | analog filter |
| bias tee | no (see below) | yes | no |
| samples | 8 bits | 8 bits | 16 bits from a 12-bit converter (whole in `cs16`; the top 8 for `rtl_tcp`) |

- **Two gain scales on an RTL-SDR.** `rtl_tcp` clients expect librtlsdr's
  scale (0–49.6 dB over the LNA and mixer, VGA fixed), so `rtl_tcp` gain
  commands and the `-g` option use it. `SDR0` uses the driver's own scale
  and lets a client set each stage.
- **Bias tee on an RTL-SDR** is refused by the `sdr-rtl` driver, which has
  not established the pin's polarity.
- **A sample-rate change** stops and restarts the radio's stream, leaving
  a short gap in the samples.
- **On an RTL-SDR every change pauses the stream** for about 60 ms, so a
  retune is a clean gap rather than samples of unknown tuning.
- **A USRP through `rtl_tcp` wants gain.** UHD delivers 16-bit samples
  and `rtl_tcp` carries the top 8 of them, so a signal under 1/256 of full
  scale is left one bit: its sign. That is less of a loss than it sounds
  — on the bench a B206mini at 40 dB gave an `rtl_tcp` client only the
  values 127 and 128, and a P25 control channel was still decoded from
  them, with a few errors — but levels mean nothing and a weak signal
  beside a strong one is gone. More gain helps (at 65 dB the same client
  had six levels and a clean decode); `SDR0` in `cs16`, the default for a
  USRP, keeps all 16 bits and is the way to use one for real work. UHD's
  own 8-bit wire format does not help: it makes the same cut inside the
  radio, and its `peak` scaling reached only 20 dB of lift on a B206mini.
- **A USRP sets the rate it can.** Asked for 32 Msps, a B206mini set 30.72
  Msps. An `SDR0` client is told the rate actually set; an `rtl_tcp`
  client is not.
- **`rtl_tcp` commands that are always refused:** direct sampling, offset
  tuning, test mode, crystal frequency and IF-stage gain.

## The example client

`examples/client.rs` speaks `SDR0` by default and writes samples to
stdout. It needs the `auth` feature.

```text
client [options] <host:port | /path/to/socket>
  -k <file>      prove this private key (OpenSSH Ed25519, no passphrase)
  -f <hz>        set the frequency
  -s <sps>       set the sample rate
  -g <dB>        set the gain
  -l <stage>=<n> set a gain stage (amp, lna, mixer, vga, pga) to level n
  -n <samples>   take this many samples, to stdout (default: none)
  -F <format>    as cu8, cs8 or cs16 (default: the radio's own width)
  -r             speak rtl_tcp instead (samples are cu8; -l and -F do not apply)
```

```sh
alias client='cargo run --release --features auth --example client --'

client radio.local:1234                                  # describe the radio
client -k ~/.ssh/sdr-net -f 100M -s 2.4M radio.local:1234   # set it remotely, take no samples
client -l lna=12 -l vga=5 -n 4.8M radio.local:1234 > iq.cs8 # 4.8 million samples
client -F cs16 -n 1M /run/sdr_net.sock > iq.cs16         # over the Unix socket
client -r -n 1M radio.local:1234 > iq.cu8                # as an rtl_tcp client
```

## The library

```toml
[dependencies]
sdr-net = "0.1"
```

| Module | |
|---|---|
| `sdr_net::sdr` | `SDR0`: its frames, requests, messages and sample formats, and the two calls a client needs |
| `sdr_net::rtl` | `rtl_tcp`: its header and commands, kept for compatibility |
| `sdr_net::Server` | the server, generic over `Radio` |
| `sdr_net::DriverRadio` | the `Radio` for an RTL-SDR, HackRF or USRP, through [sdr-driver] |
| `sdr_net::auth` | Ed25519 keys read from OpenSSH files |

### Running a server

```rust,no_run
use sdr_net::{DriverRadio, Event, Radio, Server};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut radio = DriverRadio::open("")?; // or "rtl:", "hackrf:", "uhd:type=b200"
    radio.set_rate(2.048e6)?;
    radio.set_freq(100e6)?;

    let mut server = Server::bind(radio, "127.0.0.1:1234")?;
    // Runs until the radio or a listener fails.
    let why = server.run(&mut |event| match event {
        Event::Refused(peer, asked, why) => eprintln!("{peer}: {asked} refused: {why}"),
        other => eprintln!("{other:?}"),
    });
    Err(why.into())
}
```

`Server::serve_until_idle` serves from the first client's arrival until
the last one leaves, and returns what the radio counted.

Authority is three settings:

```rust
use sdr_net::{Radio, Server};

fn authority<R: Radio>(server: &mut Server<R>) -> Result<(), Box<dyn std::error::Error>> {
    // Clients of the Unix socket.
    #[cfg(unix)]
    server.listen_unix("/run/sdr_net.sock")?;
    // TCP clients from these addresses.
    server.control_from(["192.168.1.20".parse()?]);
    // Clients that prove one of these keys (the `auth` feature).
    #[cfg(feature = "auth")]
    {
        let keys = std::fs::read_to_string("authorized_keys")?;
        server.authorized_keys(sdr_net::auth::authorized_keys(&keys)?);
    }
    Ok(())
}
```

### Writing an SDR0 client

```rust,no_run
use std::io::Write;
use std::net::TcpStream;

use sdr_net::sdr::{self, Ask, Message, Request};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut server = TcpStream::connect("127.0.0.1:1234")?;
    sdr::hello(&mut server)?; // `SDR0` there and back

    server.write_all(&Request { id: 1, ask: Ask::Freq(162.55e6) }.to_bytes())?;
    server.write_all(&Request { id: 2, ask: Ask::Stream(true) }.to_bytes())?;
    loop {
        match sdr::read_message(&mut server)? {
            Message::Radio(info) => println!("{:?}: {}", info.kind, info.label),
            Message::State(state) => println!("{} Hz at {} samples per second", state.freq_hz, state.rate_sps),
            Message::Control { points, controls } => println!("{points} points, in control: {controls}"),
            Message::Reply { id, status, message } => println!("request {id}: {status:?} {message}"),
            Message::Samples { index, format, data } => {
                let samples = format.decode(&data); // I and Q as i16, whatever the format
                println!("{} samples from number {index}", samples.len());
            }
            Message::Challenge(challenge) => {
                // With a key (the `auth` feature):
                // Request { id: 3, ask: Ask::Prove(key.sign(&challenge)) }
                let _ = challenge;
            }
        }
    }
}
```

### Serving another radio

`Server` works with anything that implements `Radio`. The required
methods are a label, the current state, frequency, rate, gain, reading
samples and stopping. Everything else (a description of the radio, gain
stages, AGC, ppm, bandwidth, bias tee) has a default that reports it as
unknown or refuses it.

Samples are `Iq`: I and Q as `i16`, full scale ±32768 whatever the
converter's width.

```rust,no_run
use sdr_net::{Iq, Radio, Result, Server, State, Stopped};

/// A carrier at a quarter of the sample rate.
#[derive(Default)]
struct Tone {
    phase: usize,
    samples: u64,
    set: State,
}

impl Radio for Tone {
    fn label(&self) -> String {
        "a test tone".into()
    }

    fn state(&self) -> State {
        self.set.clone()
    }

    fn set_freq(&mut self, hz: f64) -> Result<()> {
        self.set.freq_hz = hz;
        Ok(())
    }

    fn set_rate(&mut self, sps: f64) -> Result<()> {
        self.set.rate_sps = sps;
        Ok(())
    }

    fn set_gain(&mut self, db: f64) -> Result<()> {
        self.set.gain_db = db;
        Ok(())
    }

    fn read(&mut self, buf: &mut [Iq]) -> Result<usize> {
        const TURN: [(i16, i16); 4] = [(25_000, 0), (0, 25_000), (-25_000, 0), (0, -25_000)];
        std::thread::sleep(std::time::Duration::from_millis(10)); // a radio paces itself
        for sample in buf.iter_mut() {
            let (i, q) = TURN[self.phase];
            *sample = Iq { i, q };
            self.phase = (self.phase + 1) % 4;
        }
        self.samples += buf.len() as u64;
        Ok(buf.len())
    }

    fn stop(&mut self) -> Result<Stopped> {
        let samples = core::mem::take(&mut self.samples);
        Ok(Stopped { samples, lost: 0 })
    }
}

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let why = Server::bind(Tone::default(), "127.0.0.1:1234")?.run(&mut |_| {});
    Err(why.into())
}
```

### Without std

The crate is `no_std` (with `alloc`) at its core. With
`default-features = false` you keep the `Radio` trait and both protocol
modules, each with its types, its encoding and an `apply` function that
carries out one request on a radio. That is enough to build a server on
your own network stack.

```rust
use sdr_net::rtl::{self, Command, Header};
use sdr_net::sdr::Format;
use sdr_net::{Iq, Radio};

/// Serve one `rtl_tcp` client. `send` and `received` are the connection:
/// bytes out, and the next 5 bytes in once they have all arrived.
fn serve_one(
    radio: &mut impl Radio,
    mut send: impl FnMut(&[u8]),
    mut received: impl FnMut() -> Option<[u8; Command::LEN]>,
) {
    let header = Header {
        tuner: radio.tuner(),
        gain_count: radio.gains_db().len() as u32,
    };
    send(&header.to_bytes());

    let mut samples = [Iq::default(); 2048];
    let mut bytes = Vec::new();
    loop {
        while let Some(command) = received() {
            let _ = rtl::apply(radio, Command::parse(command)); // a refusal is never answered
        }
        match radio.read(&mut samples) {
            Ok(n) => {
                bytes.clear();
                Format::Cu8.encode(&samples[..n], &mut bytes);
                send(&bytes);
            }
            Err(_) => break, // the radio is gone
        }
    }
    let _ = radio.stop();
}
```

### Source layout

| Path | |
|---|---|
| `src/sdr/mod.rs` | the `SDR0` protocol |
| `src/sdr/server.rs` | the server's side of an `SDR0` conversation |
| `src/rtl/mod.rs` | the `rtl_tcp` protocol |
| `src/rtl/server.rs` | the server's side of an `rtl_tcp` conversation |
| `src/server.rs` | what both share: listeners, clients, authority, the radio loop |
| `src/radio.rs` | the `Radio` trait |
| `src/driver.rs` | `DriverRadio`, over [sdr-driver] |
| `src/auth.rs` | Ed25519 keys |
| `src/main.rs` | the `sdr_net` command |

`rtl` is the compatibility layer and depends on `sdr`, never the reverse;
new capabilities go into `sdr`.

## Features

| Feature | Adds | Needs |
|---|---|---|
| `std` (default) | `Server`; `sdr::hello` and `sdr::read_message` for clients | `std::net`, threads |
| `rtl` (default) | `DriverRadio` and the binary, for an RTL2832U with an R820T/R820T2 | nothing (pure Rust, over nusb) |
| `hackrf` (default) | the same, for a HackRF | nothing (pure Rust, over nusb) |
| `uhd` | the same, for a USRP B200, B210, B205mini, B206mini | libuhd (see [sdr-uhd]'s README) |
| `auth` | `sdr_net::auth`, `Server::authorized_keys`, the `-k` option, the example client | the `ed25519-dalek` and `getrandom` crates |

`uhd` finds libuhd under `$SDRPREFIX` (default `~/.sdr/prefix`), as
[sdr-uhd] does; on Linux the binary is linked with that path, so it runs
without `LD_LIBRARY_PATH`.

`uhd` links libuhd, which is GPL-3.0-or-later: a binary built with it and
given to anyone else comes under GPLv3 (see [sdr-uhd]'s README). That is
why it is off by default.

```sh
cargo build --release --no-default-features --features rtl      # an RTL-SDR only
cargo build --release --features auth                           # with key authority
cargo build --release --features uhd                            # all three radios
```

## Status

**Tested on hardware: one RTL-SDR (R820T), on macOS, over loopback.**

- Sample rates of 0.25, 1.024, 2.048, 2.4 and 2.88 Msps arrived at the
  rate asked, to three decimals.
- 69 million samples through gain, rate and frequency changes with none
  lost by the radio and none dropped for the client.
- An `rtl_tcp` client and two `SDR0` clients (`cs8` and `cs16`) connected
  together received identical samples, bit for bit.
- Each kind of authority took control as the table says: an address, the
  Unix socket, a key from `ssh-keygen`, and combinations. A client with
  the wrong key gained nothing, and the key holder regained control after
  reconnecting.
- **A known signal, received.** Tuned to 852.0 MHz at 2.4 Msps with an
  antenna, the P25 control channel at 851.1625 MHz was 11 dB over its
  neighbours and under 0.2 kHz (0.2 ppm) from nominal. Through `SDR0` in
  `cs8` it gave 28 frame syncs in 1.5 s, each a full match, at least 24
  of them followed by the site's NAC (3C4); through `rtl_tcp`, from the
  same radio at the same time, 28 syncs and at least 26 with that NAC.
  (The signal was weak here — samples of ±10 in 128 at full gain — and
  the NAC is read without its error correction.) An empty channel in the
  same capture gave no sync.

**Tested on hardware: one USRP B206mini, on macOS over USB 3 and
loopback, with UHD 4.10.**

- It was described as what it is: a USRP, 12 bits, 50 MHz to 6 GHz, 0.22
  to 56 Msps, one PGA stage of 77 levels.
- 1, 2.048, 4, 8, 16 and 20 Msps in `cs16`, and 8 Msps in `cs8`, each
  arrived at the rate set with no samples lost by the radio and none
  dropped for the client. Asked for 32 Msps it set and delivered 30.72.
- The PGA was set by level and by dB; a stage it does not have (LNA) and
  a rate below its range (0.1 Msps) were refused with UHD's reason.
- An `rtl_tcp` client beside an `SDR0` `cs16` client received the top
  byte of the same samples.
- **A known signal, received.** Tuned to 852.0 MHz at 4.8 Msps with an
  antenna, the P25 control channel at 851.1625 MHz was 0.3 kHz (0.4 ppm)
  from nominal. Through `SDR0` in `cs16` it gave 29 frame syncs in 1.5 s
  at 40 dB and 27 at 65 dB, each a full match and each followed by the
  site's NAC (3C4), bar one frame. Through `rtl_tcp`, from the same radio
  at the same time: 28 syncs at 65 dB, all NAC 3C4; and 28 at 40 dB, where
  the stream was down to two values (see
  [above](#what-each-radio-supports)), with two of the NACs misread. An
  empty channel in the same capture gave no sync.

**Tested on hardware: one HackRF Pro, on macOS over loopback.**

- It was described as what it is: a HackRF Pro, 8 bits, 1 MHz to 6 GHz, 1
  to 20 Msps, with its amp (2 levels), LNA (6) and VGA (32).
- 2, 4, 8, 10, 16 and 20 Msps in `cs8`, and 20 Msps in `cs16`, each
  arrived at the rate set with no samples lost by the radio and none
  dropped for the client.
- The LNA and VGA were set by level and the overall gain by dB; a stage it
  does not have (mixer) and a rate below its range (0.5 Msps) were refused
  with the driver's reason.
- An `rtl_tcp` client beside an `SDR0` `cs8` client at 8 Msps received
  identical samples, bit for bit.
- **A known signal, received.** Tuned to 852.0 MHz at 4.8 Msps with an
  antenna, the capture held a P25 control channel at 851.1625 MHz, 22 dB
  over its neighbours and 0.5 kHz (0.6 ppm) from nominal. Demodulated
  from the server's samples it gave 30 frame syncs in 1.5 s, every one a
  100% match, each followed by the site's own NAC (3C4) — through `SDR0`
  and, from the same radio at the same time, through `rtl_tcp` (29). So
  the tuning lands where it says, I and Q are the right way round, and
  the samples arrive intact in both protocols. A quiet channel and an
  empty one in the same capture gave no sync.
- It needs gain to hear anything: as it opens (LNA 16 dB, VGA 20 dB) the
  samples were ±1; the capture above was at LNA 40 dB, VGA 48 dB.
- **The RF amp**, switched on from a client across the network (with a
  passive whip on the port): the control channel's power rose 18 dB and
  fell back when it was switched off, the channel decoding throughout.
- **The bias tee** was switched on and off the same way and the radio
  accepted both. With nothing on the port to draw current there was
  nothing to measure.

All three radios, then, have received the same known signal through the
server in both protocols, with I and Q the right way round and no samples
lost.

**Tested with a stock client: Gqrx 2.17.6, against the RTL-SDR.**

- Gqrx (device string `rtl_tcp=127.0.0.1:12345`) connected, read the
  header ("a R820T tuner with 29 RF and 0 IF gains") and was served as
  an `rtl_tcp` client in control.
- Its settings reached the radio: sample rate, frequency (it retuned the
  hardware as it was moved about the band) and gain (its slider at 49.6
  dB set the tuner to its top step).
- It received the signal: with its DSP running, the P25 control channel
  at 851.1625 MHz read 13 to 15 dB stronger than an empty channel
  nearby, steadily, and again after its DSP was stopped and restarted.
- An `SDR0` client connected beside it saw the radio as Gqrx had set it
  and was told it was not in control.
- While Gqrx's DSP is stopped it does not read its socket, so the server
  drops samples for it once its queue is full, as `rtl_tcp` itself does.
  The log's count of bytes dropped for Gqrx matched those pauses.

**Tested with a stock client: Gqrx 2.17.6, against the USRP B206mini.**

- Gqrx took the USRP for an R820T and worked as it does with a dongle:
  connected, set the rate, frequency and gain, and received.
- The P25 control channel read 15 dB stronger than an empty channel with
  Gqrx's gain at its top (49.6 dB, which set the USRP's PGA to 49 dB),
  and 3.5 dB stronger at Gqrx's default (24.7 dB). Nothing was lost or
  dropped.
- Gqrx's gain stops at 49.6 dB, librtlsdr's top step, so through it the
  upper 27 dB of the USRP's 76 dB are out of reach. An `SDR0` client, or
  the server's own `-g`, can set them.

**Tested with a stock client: Gqrx 2.17.6, against the HackRF Pro.**

- Gqrx took the HackRF for an R820T too, and set its rate, frequency and
  gain. Nothing was lost or dropped.
- With Gqrx's gain at its top (49.6 dB, which set the HackRF to LNA 40
  dB, VGA 8 dB) the P25 control channel read 28 dB stronger than an empty
  channel.
- At Gqrx's default gain (24.7 dB: LNA 24 dB, VGA 0) the HackRF's samples
  were all but zero and Gqrx read about −115 dBFS everywhere. Turn the
  gain up; as with the USRP, what lies above 49.6 dB is beyond Gqrx's
  slider.

So Gqrx has now driven all three radios through the server as if each
were an RTL-SDR.

**Tested across a network: the server here, the example client on a
second Mac, over Wi-Fi (802.11be, 6 GHz).**

- **A known signal, across the network.** Samples from a HackRF Pro,
  captured on the second machine in each protocol, each held the P25
  control channel: 28 frame syncs in 1.5 s through `SDR0`, 31 through
  `rtl_tcp`, every one followed by the site's NAC.
- **A HackRF Pro at 8, 16 and 20 Msps** in `cs8` (up to 40 MB/s): every
  sample arrived, none missed.
- **A USRP in `cs16` outran the link, and the client knew by how much.**
  At 8 Msps (32 MB/s) one gap of 261,120 samples; at 16, 20 and 30.72
  Msps (64 to 123 MB/s) more than half the samples were dropped for that
  client. Its count of samples missed, from the frame numbers, matched
  the server's count of bytes dropped for it. The radio lost nothing in
  any of these runs: a link too slow for one client costs that client
  only.
- **A narrower format fits a slower link.** The same USRP at 20 Msps,
  asked for in `cs8`, lost 1% of its samples rather than most of them.
- **Authority across the network.** With the second machine's address
  trusted (`-c`) and a key given (`-k`): a client on the server's own
  machine had no authority and could not retune; one from the trusted
  address had 1 point and could; with the key from that address, 5; with
  the key from the server's machine, 4 — and that one was not in control
  while the 5-point client was connected.

**Tested across a network the other way: the server and a HackRF Pro on
the second Mac, Gqrx on this one.**

- Gqrx 2.17.6, given the second Mac's address (`rtl_tcp=<address>:12345`), connected over Wi-Fi,
  took the far HackRF for an R820T, and set its rate, frequency and gain.
- With its gain at the top, the P25 control channel read 13 to 19 dB
  stronger than an empty channel, steadily; 92 million samples crossed
  the network with none lost by the radio and none dropped for Gqrx.
- Captures taken from that far radio with the example client decoded the
  control channel in both protocols (28 frame syncs each, every one with
  the site's NAC).

**Tested on Linux: a Raspberry Pi 5 (Debian 13, arm64), on wired
Ethernet.**

- **The test suite passes there**, all of it, built on the Mac as a
  static binary and run on the Pi.
- **The server ran there with a USRP B206mini**, built on the Pi against
  its UHD 4.10. (This found a fault: with `uhd` the binary would not link
  on Linux. `build.rs` now passes the linker libuhd's prefix, as sdr-uhd
  asks of a crate that builds a binary.)
- From the Mac, the USRP was described, set and streamed: 8 and 20 Msps
  in `cs16`, and 20 Msps in `cs8`, arrived whole. At 30.72 Msps in `cs16`
  and at 61.44 Msps in `cs8` (both 123 MB/s, the Gigabit link's worth)
  under 2% of the samples were dropped for the client, and counted. The
  radio lost nothing at any rate: a Pi 5 keeps up with the USRP at 61.44
  Msps.
- Gqrx on the Mac connected to the Pi's server over the network, set the
  radio and received from it, with nothing dropped.
- The known signal was too weak at the Pi's antenna to settle anything
  there: 3 to 4 dB over its neighbours, about eleven frame syncs in 1.5 s
  where a good signal gives 28, the NAC mostly misread, and no better at
  full gain. The channel had not moved: a radio on the Mac heard it on
  the same frequency at the same moment, and the system's other three
  control frequencies were silent at both places. The transport is proven
  on Linux; reception is proven on the Mac.

**Tested across three machines: a HackRF Pro served from the second Mac,
heard at once by the Pi (Linux) and this Mac.**

- The Pi's client, in `rtl_tcp`, and this Mac's, in `SDR0`, received the
  same samples at the same time: a stretch of one stream was found, byte
  for byte, in the other.
- Captures taken on the Pi decoded the known signal in both protocols (26
  and 27 frame syncs in 1.5 s, each a full match with the site's NAC). So
  a Linux client receives it whole; what was weak earlier was the antenna
  at the Pi, not Linux.
- The first to connect controlled; the other was told it did not.

**Tested on Linux with an RTL-SDR: the same Pi, the static build.**

- The server, cross-compiled on the Mac as one static binary (`rtl` and
  `hackrf`, no libraries needed), opened the dongle as an ordinary user
  — the usual udev rule was in place — with the kernel's DVB driver for
  it loaded.
- **A known signal, received on Linux.** The P25 control channel was 26
  dB over the floor at the Pi and decoded in both protocols: 29 frame
  syncs in 1.5 s through `SDR0`, 28 through `rtl_tcp`, each a full match
  with the site's NAC. (So the Pi's place is a good one; the USRP's weak
  reception there was its antenna.)
- 0.25, 1.024, 2.048, 2.4 and 2.88 Msps each arrived whole at the rate
  set, with nothing lost by the radio and nothing dropped.

**Tested on Linux with a HackRF Pro: the same Pi, the same static
build.**

- It opened as an ordinary user and was described, set and streamed from
  the Mac.
- **A known signal, received.** The P25 control channel decoded in both
  protocols; captured over the same moment, the two streams were the same
  samples and gave the same result: 27 frame syncs in 1.5 s, each a full
  match with the site's NAC.
- 2, 8, 16 and 20 Msps each arrived whole at the client. At 20 Msps the
  radio itself reported 192 samples lost out of 100 million — the first
  loss any radio has reported in these tests, and at the lower rates
  there was none.

So each of the three radios has been served from macOS and from Linux,
in both protocols.

**Not tested at all:** a stock client other than Gqrx.

**Tested without hardware:** the test suite runs the server end to end
against `sdr-rtl`'s simulated dongle and against a test radio, in both
protocols.

## License

MIT OR Apache-2.0, as the sdr-* drivers are. A binary built with the `uhd`
feature links libuhd and comes under GPLv3 when given to anyone else (see
[Features](#features)).

[sdr-rtl]: https://crates.io/crates/sdr-rtl
[sdr-hackrf]: https://crates.io/crates/sdr-hackrf
[sdr-uhd]: https://crates.io/crates/sdr-uhd
[sdr-driver]: https://crates.io/crates/sdr-driver
