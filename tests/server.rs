//! The server against a radio made of counters: what the first client
//! sends reaches the radio, what the radio makes reaches every client.

#![cfg(feature = "std")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use sdr_net::rtl::R820T_GAINS_DB;
use sdr_net::sdr::{self, Ask, Format, Message, Request, Status};
use sdr_net::{
    Asked, Command, Error, Event, Header, Info, Iq, Kind, Protocol, Radio, Result, Server, Stage,
    StageInfo, State, Stopped, Tuner,
};

#[derive(Default)]
struct Seen {
    calls: Vec<String>,
    stops: u32,
}

/// Hands out samples that are, as `rtl_tcp` sends them, a counting byte
/// stream; in pieces, at about half a million a second.
struct Counter {
    seen: Arc<Mutex<Seen>>,
    next: u8,
    made: u64,
    fail_reads: bool,
    set: State,
}

impl Counter {
    fn new() -> (Counter, Arc<Mutex<Seen>>) {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let radio = Counter {
            seen: seen.clone(),
            next: 0,
            made: 0,
            fail_reads: false,
            set: State {
                freq_hz: 100e6,
                rate_sps: 2e6,
                gain_db: 0.0,
                levels: vec![(Stage::Lna, 0)],
            },
        };
        (radio, seen)
    }

    fn note(&mut self, call: String) -> Result<()> {
        self.seen.lock().unwrap().calls.push(call);
        Ok(())
    }
}

impl Radio for Counter {
    fn label(&self) -> String {
        "a counter".into()
    }

    fn info(&self) -> Info {
        Info {
            kind: Kind::Other,
            label: self.label(),
            native_bits: 8,
            freq_range_hz: (1.0, 6e9),
            rate_range_sps: (1e6, 20e6),
            stages: vec![StageInfo {
                stage: Stage::Lna,
                levels_db: vec![0.0, 8.0, 16.0],
            }],
        }
    }

    fn state(&self) -> State {
        self.set.clone()
    }

    fn set_freq(&mut self, hz: f64) -> Result<()> {
        self.set.freq_hz = hz;
        self.note(format!("freq {hz}"))
    }

    fn set_stage_level(&mut self, stage: Stage, level: u16) -> Result<()> {
        if stage != Stage::Lna || level > 2 {
            return Err(Error::Unsupported {
                backend: "counter",
                what: format!("{} level {level}", stage.key()),
            });
        }
        self.set.levels = vec![(stage, level)];
        self.note(format!("lna {level}"))
    }

    fn set_rate(&mut self, sps: f64) -> Result<()> {
        if sps < 1e6 {
            return Err(Error::Unsupported {
                backend: "counter",
                what: "a rate under 1 Msps".into(),
            });
        }
        self.set.rate_sps = sps;
        self.note(format!("rate {sps}"))
    }

    fn set_gain(&mut self, db: f64) -> Result<()> {
        self.set.gain_db = db;
        self.note(format!("gain {db}"))
    }

    fn set_ppm(&mut self, ppm: f64) -> Result<()> {
        self.note(format!("ppm {ppm}"))
    }

    fn read(&mut self, buf: &mut [Iq]) -> Result<usize> {
        if self.fail_reads {
            return Err(Error::Device {
                backend: "counter",
                context: "read",
                message: "unplugged".into(),
            });
        }
        thread::sleep(Duration::from_millis(1));
        let n = buf.len().min(500);
        let mut next = || {
            let byte = self.next;
            self.next = self.next.wrapping_add(1);
            (byte as i16 - 128) << 8
        };
        for sample in &mut buf[..n] {
            *sample = Iq {
                i: next(),
                q: next(),
            };
        }
        self.made += n as u64;
        Ok(n)
    }

    fn stop(&mut self) -> Result<Stopped> {
        self.seen.lock().unwrap().stops += 1;
        Ok(Stopped {
            samples: core::mem::take(&mut self.made),
            lost: 0,
        })
    }
}

fn header(client: &mut impl Read) -> Header {
    let mut b = [0u8; Header::LEN];
    client.read_exact(&mut b).unwrap();
    Header::parse(b).expect("the magic")
}

fn send(client: &mut impl Write, commands: &[Command]) {
    for c in commands {
        client.write_all(&c.to_bytes()).unwrap();
    }
}

fn wait_for(seen: &Mutex<Seen>, what: &str) {
    for _ in 0..500 {
        if seen.lock().unwrap().calls.iter().any(|c| c == what) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "the radio never saw {what:?}: {:?}",
        seen.lock().unwrap().calls
    );
}

/// The bytes are the radio's count: in order from wherever a client
/// came in.
fn in_order(bytes: &[u8]) -> bool {
    bytes.windows(2).all(|w| w[1] == w[0].wrapping_add(1))
}

/// Who came, went and controlled, by client number.
fn story(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Connected {
                peer, authority, ..
            } => Some(match authority {
                Some(authority) => format!("{} in as {authority:?}", peer.id),
                None => format!("{} in", peer.id),
            }),
            Event::Authenticated(peer, authority) => {
                Some(format!("{} proved, now {authority:?}", peer.id))
            }
            Event::Uncontrolled => Some("nobody controls".into()),
            Event::Unproven(peer) => Some(format!("{} unproven", peer.id)),
            Event::Controls(peer) => Some(format!("{} controls", peer.id)),
            Event::Disconnected(peer, _) => Some(format!("{} out", peer.id)),
            Event::Idle(_) => Some("idle".into()),
            _ => None,
        })
        .collect()
}

/// Wait until the server's story so far is this.
fn wait_for_story(events: &Mutex<Vec<Event>>, expected: &[&str]) {
    for _ in 0..500 {
        if story(&events.lock().unwrap()) == expected {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "the story is {:?}, not {expected:?}",
        story(&events.lock().unwrap())
    );
}

/// Send a command until the radio has it: one sent as control changes
/// hands may be dropped.
fn send_until_seen(client: &mut impl Write, command: Command, seen: &Mutex<Seen>, what: &str) {
    for _ in 0..250 {
        send(client, &[command]);
        thread::sleep(Duration::from_millis(20));
        if seen.lock().unwrap().calls.iter().any(|c| c == what) {
            return;
        }
    }
    panic!("the radio never saw {what:?}");
}

/// A server on its own thread, its events where the test can see them.
fn serving<R: Radio + Send + 'static>(
    mut server: Server<R>,
) -> (Arc<Mutex<Vec<Event>>>, thread::JoinHandle<Server<R>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let log = events.clone();
    let thread = thread::spawn(move || {
        server
            .serve_until_idle(&mut |e| log.lock().unwrap().push(e))
            .unwrap();
        server
    });
    (events, thread)
}

fn peer_of(client: &TcpStream) -> Option<SocketAddr> {
    Some(client.local_addr().unwrap())
}

#[test]
fn the_first_client_controls_and_every_client_hears() {
    let (radio, seen) = Counter::new();
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let serving = thread::spawn(move || {
        let mut events = Vec::new();
        let stopped = server.serve_until_idle(&mut |e| events.push(e)).unwrap();
        (stopped, events)
    });

    let mut first = TcpStream::connect(addr).unwrap();
    let expected = Header {
        tuner: Tuner::R820T,
        gain_count: R820T_GAINS_DB.len() as u32,
    };
    assert_eq!(header(&mut first), expected);
    send(
        &mut first,
        &[
            Command::SetSampleRate(2_400_000),
            Command::SetFreq(162_550_000),
            Command::SetGain(207),
        ],
    );
    // The stream is the radio's bytes, in order, from the first.
    let mut a = vec![0u8; 100_000];
    first.read_exact(&mut a).unwrap();
    assert!(a.iter().enumerate().all(|(k, &b)| b == k as u8));

    // A second client gets the header and the stream from where it
    // joined; what it asks for is dropped.
    let mut second = TcpStream::connect(addr).unwrap();
    assert_eq!(header(&mut second), expected);
    send(&mut second, &[Command::SetFreq(1), Command::SetGain(1)]);
    let mut b = vec![0u8; 100_000];
    second.read_exact(&mut b).unwrap();
    assert!(in_order(&b));

    // The first still controls, while samples flow; a refusal changes
    // nothing.
    send(&mut first, &[Command::SetGainIndex(28)]);
    wait_for(&seen, "gain 49.6");
    send(
        &mut first,
        &[
            Command::SetGainIndex(99),
            Command::SetSampleRate(250_000),
            Command::SetFreqCorrection(-3),
            Command::SetBiasTee(true),
        ],
    );
    wait_for(&seen, "ppm -3");
    first.read_exact(&mut a).unwrap();
    second.read_exact(&mut b).unwrap();
    assert!(in_order(&a) && in_order(&b));

    // The first leaves: the second controls, and its stream is unbroken.
    let (first_peer, second_peer) = (peer_of(&first), peer_of(&second));
    drop(first);
    send(&mut second, &[Command::SetFreq(99_500_000)]);
    // Sent before the server has noticed, a command may still be dropped.
    for _ in 0..200 {
        if seen
            .lock()
            .unwrap()
            .calls
            .iter()
            .any(|c| c == "freq 99500000")
        {
            break;
        }
        thread::sleep(Duration::from_millis(20));
        send(&mut second, &[Command::SetFreq(99_500_000)]);
    }
    let mut rest = vec![0u8; 200_000];
    second.read_exact(&mut rest).unwrap();
    b.extend_from_slice(&rest);
    assert!(in_order(&b[100_000..]));
    drop(second);

    let (stopped, events) = serving.join().unwrap();
    let mut calls = seen.lock().unwrap().calls.clone();
    calls.dedup();
    assert_eq!(
        calls,
        [
            "rate 2400000",
            "freq 162550000",
            "gain 20.7",
            "gain 49.6",
            "ppm -3",
            "freq 99500000"
        ]
    );
    assert_eq!(seen.lock().unwrap().stops, 1);
    assert!(stopped.samples >= 200_000, "{stopped:?}");

    let ignored: Vec<Command> = events
        .iter()
        .filter_map(|e| match e {
            Event::Ignored(peer, Asked::Rtl(c)) if peer.addr == second_peer => Some(*c),
            Event::Ignored(..) => panic!("only the second was ignored: {e:?}"),
            _ => None,
        })
        .collect();
    assert_eq!(ignored[..2], [Command::SetFreq(1), Command::SetGain(1)]);
    assert!(
        ignored[2..]
            .iter()
            .all(|c| *c == Command::SetFreq(99_500_000))
    );
    let refused: Vec<Command> = events
        .iter()
        .filter_map(|e| match e {
            Event::Refused(peer, Asked::Rtl(c), _) if peer.addr == first_peer => Some(*c),
            _ => None,
        })
        .collect();
    assert_eq!(
        refused,
        [
            Command::SetGainIndex(99),
            Command::SetSampleRate(250_000),
            Command::SetBiasTee(true)
        ]
    );
    // In order: the first comes and controls, the second comes; the
    // first leaves, the second controls, leaves, and the radio idles.
    assert_eq!(
        story(&events),
        [
            "1 in",
            "1 controls",
            "2 in",
            "1 out",
            "2 controls",
            "2 out",
            "idle"
        ]
    );
    for e in &events {
        if let Event::Disconnected(_, s) = e {
            assert!(s.sent_bytes >= 200_000 && s.dropped_bytes == 0, "{s:?}");
        }
    }
}

/// The radio stops when the last client leaves and starts for the next.
#[test]
fn the_radio_idles_between_clients() {
    let (radio, seen) = Counter::new();
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let serving = thread::spawn(move || {
        let first = server.serve_until_idle(&mut |_| {}).unwrap();
        let second = server.serve_until_idle(&mut |_| {}).unwrap();
        (first, second)
    });
    for _ in 0..2 {
        let mut client = TcpStream::connect(addr).unwrap();
        header(&mut client);
        let mut samples = vec![0u8; 50_000];
        client.read_exact(&mut samples).unwrap();
        assert!(in_order(&samples));
        drop(client);
        // The server has let go of this one before the next arrives.
        let stops = seen.lock().unwrap().stops;
        for _ in 0..500 {
            if seen.lock().unwrap().stops > stops {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    let (first, second) = serving.join().unwrap();
    assert!(first.samples >= 25_000 && second.samples >= 25_000);
    assert_eq!(seen.lock().unwrap().stops, 2);
}

/// A dial being turned sends a burst; the radio tunes once, to the last.
#[test]
fn a_burst_of_one_setting_is_applied_once() {
    let (radio, seen) = Counter::new();
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let serving = thread::spawn(move || server.serve_until_idle(&mut |_| {}).unwrap());

    let mut client = TcpStream::connect(addr).unwrap();
    let burst: Vec<u8> = (0..50u32)
        .flat_map(|k| Command::SetFreq(100_000_000 + k).to_bytes())
        .chain(Command::SetGain(100).to_bytes())
        .collect();
    client.write_all(&burst).unwrap();
    wait_for(&seen, "gain 10");
    drop(client);
    serving.join().unwrap();
    assert_eq!(seen.lock().unwrap().calls, ["freq 100000049", "gain 10"]);
}

/// A client that stops reading holds up neither the radio nor the other
/// clients, and is let go of when it leaves.
#[test]
fn a_client_that_does_not_read_holds_nobody_up() {
    let (radio, _seen) = Counter::new();
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let serving = thread::spawn(move || server.serve_until_idle(&mut |_| {}).unwrap());

    let stalled = TcpStream::connect(addr).unwrap();
    let mut reading = TcpStream::connect(addr).unwrap();
    header(&mut reading);
    let mut samples = vec![0u8; 1_500_000];
    reading.read_exact(&mut samples).unwrap();
    assert!(in_order(&samples));
    drop(stalled);
    reading.read_exact(&mut samples[..100_000]).unwrap();
    drop(reading);
    let stopped = serving.join().unwrap();
    assert!(stopped.samples >= 800_000);
}

#[test]
fn a_radio_that_fails_ends_the_server() {
    let (mut radio, seen) = Counter::new();
    radio.fail_reads = true;
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let serving = thread::spawn(move || server.run(&mut |_| {}));

    let mut client = TcpStream::connect(addr).unwrap();
    header(&mut client);
    let mut rest = Vec::new();
    let _ = client.read_to_end(&mut rest);
    assert!(rest.is_empty());
    let why = serving.join().unwrap().to_string();
    assert!(why.contains("unplugged"), "{why}");
    assert_eq!(seen.lock().unwrap().stops, 1);
}

/// How many of a client's commands were dropped.
fn ignored(events: &Mutex<Vec<Event>>, id: u64) -> usize {
    let events = events.lock().unwrap();
    let from = |e: &&Event| matches!(e, Event::Ignored(peer, _) if peer.id == id);
    events.iter().filter(from).count()
}

/// Send a command until the server has dropped one more of this
/// client's.
fn send_until_ignored(
    client: &mut impl Write,
    command: Command,
    events: &Mutex<Vec<Event>>,
    id: u64,
) {
    let before = ignored(events, id);
    for _ in 0..250 {
        send(client, &[command]);
        thread::sleep(Duration::from_millis(20));
        if ignored(events, id) > before {
            return;
        }
    }
    panic!("client {id}'s {command:?} was never dropped");
}

/// With a trusted address set, only a client from it controls: it takes
/// control when it comes, nobody has it when it goes, and it has it
/// again on returning. A client from elsewhere only listens.
#[test]
fn only_a_trusted_address_controls_and_it_regains_control() {
    let (radio, seen) = Counter::new();
    // One listener for both families, so that two clients on this
    // machine differ by address: `::1` and (mapped) `127.0.0.1`.
    let mut server = Server::bind(radio, "[::]:0").unwrap();
    let port = server.local_addr().unwrap().port();
    server.control_from(["127.0.0.1".parse().unwrap()]);
    let (events, thread) = serving(server);

    // Alone, a client without authority hears the radio as it was set.
    let mut ordinary = TcpStream::connect(("::1", port)).unwrap();
    header(&mut ordinary);
    send_until_ignored(&mut ordinary, Command::SetGain(10), &events, 1);
    let mut samples = vec![0u8; 50_000];
    ordinary.read_exact(&mut samples).unwrap();
    assert!(in_order(&samples));

    let Ok(mut trusted) = TcpStream::connect(("127.0.0.1", port)) else {
        eprintln!("no listener for both families here: not run");
        return;
    };
    let mut told = vec!["1 in", "2 in as Address", "2 controls"];
    wait_for_story(&events, &told);
    send_until_seen(&mut trusted, Command::SetFreq(7), &seen, "freq 7");

    // It goes: nobody controls.
    drop(trusted);
    told.extend(["2 out", "nobody controls"]);
    wait_for_story(&events, &told);
    send_until_ignored(&mut ordinary, Command::SetFreq(8), &events, 1);

    // It comes back: control is its own again. Between two of the same
    // authority the one that came last has it — so a client that lost
    // its connection has the radio back from the one it lost.
    let mut trusted = TcpStream::connect(("127.0.0.1", port)).unwrap();
    told.extend(["3 in as Address", "3 controls"]);
    wait_for_story(&events, &told);
    send_until_seen(&mut trusted, Command::SetFreq(9), &seen, "freq 9");
    let mut again = TcpStream::connect(("127.0.0.1", port)).unwrap();
    told.extend(["4 in as Address", "4 controls"]);
    wait_for_story(&events, &told);
    send_until_ignored(&mut trusted, Command::SetFreq(6), &events, 3);
    send_until_seen(&mut again, Command::SetFreq(10), &seen, "freq 10");
    // And when that one goes, the one before it has it again.
    drop(again);
    told.extend(["4 out", "3 controls"]);
    wait_for_story(&events, &told);

    drop((ordinary, trusted));
    thread.join().unwrap();
    let mut calls = seen.lock().unwrap().calls.clone();
    calls.dedup();
    assert_eq!(calls, ["freq 7", "freq 9", "freq 10"]);
}

/// A client on the Unix socket has authority; the socket's file is the
/// server's to make and to take away.
#[cfg(unix)]
#[test]
fn the_unix_socket_has_authority() {
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = std::env::temp_dir().join(format!("sdr-net-unix-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("radio.sock");
    // A socket a server left behind is replaced; a file that is no
    // socket is left alone.
    drop(UnixListener::bind(&path).unwrap());
    assert!(path.exists());
    let (radio, seen) = Counter::new();
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let note = dir.join("a file");
    std::fs::write(&note, "not a socket").unwrap();
    assert!(server.listen_unix(&note).is_err());
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "not a socket");
    server.listen_unix(&path).unwrap();
    let (events, thread) = serving(server);

    let mut ordinary = TcpStream::connect(addr).unwrap();
    send_until_ignored(&mut ordinary, Command::SetGain(10), &events, 1);
    let mut local = UnixStream::connect(&path).unwrap();
    assert_eq!(header(&mut local).tuner, Tuner::R820T);
    let mut told = vec!["1 in", "2 in as Unix", "2 controls"];
    wait_for_story(&events, &told);
    send_until_seen(&mut local, Command::SetFreq(7), &seen, "freq 7");
    // It hears the radio as any client does.
    let mut samples = vec![0u8; 100_000];
    local.read_exact(&mut samples).unwrap();
    assert!(in_order(&samples));

    drop(local);
    told.extend(["2 out", "nobody controls"]);
    wait_for_story(&events, &told);
    send_until_ignored(&mut ordinary, Command::SetFreq(8), &events, 1);
    drop(ordinary);

    let server = thread.join().unwrap();
    let mut calls = seen.lock().unwrap().calls.clone();
    calls.dedup();
    assert_eq!(calls, ["freq 7"]);
    assert!(path.exists());
    drop(server);
    assert!(!path.exists(), "the socket's file goes with the server");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The challenge after the header, read.
#[cfg(feature = "auth")]
fn challenged(client: &mut impl Read) -> sdr::Challenge {
    header(client);
    let mut b = [0u8; sdr_net::rtl::CHALLENGE_LEN];
    client.read_exact(&mut b).unwrap();
    sdr_net::rtl::parse_challenge(b).expect("a challenge after the header")
}

/// A client that proves a key the server holds takes control; one that
/// cannot stays as it was, and a connection has one try.
#[cfg(feature = "auth")]
#[test]
fn a_proven_key_takes_control() {
    use sdr_net::auth::SecretKey;

    let (key, other) = (
        SecretKey::from_bytes(&[5; 32]),
        SecretKey::from_bytes(&[6; 32]),
    );
    let (radio, seen) = Counter::new();
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    server.authorized_keys(vec![key.public()]);
    let (events, thread) = serving(server);

    // A client that knows nothing of keys is served as ever (the
    // challenge is forty bytes of its stream), and only listens.
    let mut ordinary = TcpStream::connect(addr).unwrap();
    challenged(&mut ordinary);
    send_until_ignored(&mut ordinary, Command::SetGain(10), &events, 1);

    // The holder proves its key and sets a frequency in one breath.
    let mut holder = TcpStream::connect(addr).unwrap();
    let asked = challenged(&mut holder);
    let proof = key.answer(&asked);
    send(&mut holder, &proof);
    send(&mut holder, &[Command::SetFreq(7)]);
    wait_for(&seen, "freq 7");
    let mut told = vec!["1 in", "2 in", "2 proved, now Key", "2 controls"];
    wait_for_story(&events, &told);

    // Another key proves nothing, and the right one after it is too late.
    let mut stranger = TcpStream::connect(addr).unwrap();
    let asked = challenged(&mut stranger);
    send(&mut stranger, &other.answer(&asked));
    told.extend(["3 in", "3 unproven"]);
    wait_for_story(&events, &told);
    send(&mut stranger, &key.answer(&asked));
    send_until_ignored(&mut stranger, Command::SetFreq(3), &events, 3);

    // The holder's proof, heard and sent again, answers another challenge.
    let mut replayer = TcpStream::connect(addr).unwrap();
    challenged(&mut replayer);
    send(&mut replayer, &proof);
    told.extend(["4 in", "4 unproven"]);
    wait_for_story(&events, &told);

    // Every challenge is its own.
    assert_ne!(challenged(&mut TcpStream::connect(addr).unwrap()), asked);
    told.extend(["5 in", "5 out"]);
    wait_for_story(&events, &told);

    // The holder goes: nobody controls.
    drop(holder);
    told.extend(["2 out", "nobody controls"]);
    wait_for_story(&events, &told);
    send_until_ignored(&mut ordinary, Command::SetFreq(8), &events, 1);

    drop((ordinary, stranger, replayer));
    thread.join().unwrap();
    let mut calls = seen.lock().unwrap().calls.clone();
    calls.dedup();
    assert_eq!(calls, ["freq 7"]);
}

/// The order of authority, climbed one client at a time and descended
/// as they leave: a trusted address (1), the Unix socket (2), a key (4),
/// a trusted address with a key (5), the Unix socket with a key (6).
#[cfg(all(unix, feature = "auth"))]
#[test]
fn more_authority_takes_control_from_less() {
    use sdr_net::Authority;
    use sdr_net::auth::SecretKey;
    use std::os::unix::net::UnixStream;

    let points = [
        Authority::Address,
        Authority::Unix,
        Authority::Key,
        Authority::AddressKey,
        Authority::UnixKey,
    ]
    .map(Authority::points);
    assert_eq!(points, [1, 2, 4, 5, 6]);

    let dir = std::env::temp_dir().join(format!("sdr-net-order-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("radio.sock");
    let key = SecretKey::from_bytes(&[5; 32]);
    let (radio, seen) = Counter::new();
    let mut server = Server::bind(radio, "[::]:0").unwrap();
    let port = server.local_addr().unwrap().port();
    server.control_from(["127.0.0.1".parse().unwrap()]);
    server.authorized_keys(vec![key.public()]);
    server.listen_unix(&path).unwrap();
    let (events, thread) = serving(server);
    let (trusted, elsewhere) = (("127.0.0.1", port), ("::1", port));

    let mut ordinary = TcpStream::connect(elsewhere).unwrap();
    let mut told = vec!["1 in"];
    wait_for_story(&events, &told);
    send_until_ignored(&mut ordinary, Command::SetFreq(9), &events, 1);

    let Ok(mut address) = TcpStream::connect(trusted) else {
        eprintln!("no listener for both families here: not run");
        return;
    };
    told.extend(["2 in as Address", "2 controls"]);
    wait_for_story(&events, &told);
    send_until_seen(&mut address, Command::SetFreq(1), &seen, "freq 1");

    let mut unix = UnixStream::connect(&path).unwrap();
    told.extend(["3 in as Unix", "3 controls"]);
    wait_for_story(&events, &told);
    send_until_seen(&mut unix, Command::SetFreq(2), &seen, "freq 2");

    let mut keyed = TcpStream::connect(elsewhere).unwrap();
    let asked = challenged(&mut keyed);
    send(&mut keyed, &key.answer(&asked));
    told.extend(["4 in", "4 proved, now Key", "4 controls"]);
    wait_for_story(&events, &told);
    send_until_seen(&mut keyed, Command::SetFreq(4), &seen, "freq 4");

    // The keeper from where they are expected: over a key alone, and
    // over the Unix socket alone.
    let mut address_key = TcpStream::connect(trusted).unwrap();
    let asked = challenged(&mut address_key);
    send(&mut address_key, &key.answer(&asked));
    told.extend(["5 in as Address", "5 proved, now AddressKey", "5 controls"]);
    wait_for_story(&events, &told);
    send_until_seen(&mut address_key, Command::SetFreq(5), &seen, "freq 5");

    let mut unix_key = UnixStream::connect(&path).unwrap();
    let asked = challenged(&mut unix_key);
    send(&mut unix_key, &key.answer(&asked));
    told.extend(["6 in as Unix", "6 proved, now UnixKey", "6 controls"]);
    wait_for_story(&events, &told);
    send_until_seen(&mut unix_key, Command::SetFreq(6), &seen, "freq 6");

    // Those below it are heard no more.
    send_until_ignored(&mut address_key, Command::SetFreq(55), &events, 5);
    send_until_ignored(&mut unix, Command::SetFreq(22), &events, 3);

    // Down again as each leaves.
    drop(unix_key);
    told.extend(["6 out", "5 controls"]);
    wait_for_story(&events, &told);
    drop(address_key);
    told.extend(["5 out", "4 controls"]);
    wait_for_story(&events, &told);
    drop(keyed);
    told.extend(["4 out", "3 controls"]);
    wait_for_story(&events, &told);
    drop(unix);
    told.extend(["3 out", "2 controls"]);
    wait_for_story(&events, &told);
    send_until_seen(&mut address, Command::SetFreq(11), &seen, "freq 11");
    drop(address);
    told.extend(["2 out", "nobody controls"]);
    wait_for_story(&events, &told);
    drop(ordinary);
    told.extend(["1 out", "idle"]);
    wait_for_story(&events, &told);

    thread.join().unwrap();
    let mut calls = seen.lock().unwrap().calls.clone();
    calls.dedup();
    assert_eq!(
        calls,
        ["freq 1", "freq 2", "freq 4", "freq 5", "freq 6", "freq 11"]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The next message that is not samples.
fn told(client: &mut impl Read) -> Message {
    loop {
        match sdr::read_message(client).unwrap() {
            Message::Samples { .. } => {}
            other => return other,
        }
    }
}

fn ask(client: &mut impl Write, id: u32, ask: Ask) {
    client.write_all(&Request { id, ask }.to_bytes()).unwrap();
}

/// The reply to a request, and the messages that came before it.
fn answer(client: &mut impl Read, id: u32) -> (Status, String, Vec<Message>) {
    let mut before = Vec::new();
    loop {
        match told(client) {
            Message::Reply {
                id: of,
                status,
                message,
            } if of == id => return (status, message, before),
            other => before.push(other),
        }
    }
}

/// The next frame of samples: the number of its first, their format,
/// and as `rtl_tcp` would send them.
fn samples(client: &mut impl Read) -> (u64, Format, Vec<u8>) {
    loop {
        if let Message::Samples {
            index,
            format,
            data,
        } = sdr::read_message(client).unwrap()
        {
            let mut cu8 = Vec::new();
            Format::Cu8.encode(&format.decode(&data), &mut cu8);
            assert_eq!(cu8.len() * format.bytes_per_sample(), data.len() * 2);
            return (index, format, cu8);
        }
    }
}

/// An `SDR0` client is told what the radio is and how it is set, has an
/// answer to everything it asks, hears every change, and takes samples
/// when it asks for them, numbered and in the format it chooses.
#[test]
fn an_sdr0_client_is_told_asked_and_answered() {
    let (radio, seen) = Counter::new();
    let described = radio.info();
    let server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let (events, thread) = serving(server);

    let mut client = TcpStream::connect(addr).unwrap();
    sdr::hello(&mut client).unwrap();
    assert_eq!(told(&mut client), Message::Radio(described));
    let Message::State(opened) = told(&mut client) else {
        panic!("how the radio is set comes second");
    };
    assert_eq!((opened.freq_hz, opened.rate_sps), (100e6, 2e6));
    let standing = Message::Control {
        points: 0,
        controls: true,
    };
    assert_eq!(told(&mut client), standing);

    // Done, and the state that came of it.
    ask(&mut client, 1, Ask::Freq(162.55e6));
    assert_eq!(answer(&mut client, 1).0, Status::Done);
    let Message::State(now) = told(&mut client) else {
        panic!("a change is followed by the state");
    };
    assert_eq!(now.freq_hz, 162.55e6);
    // Refused, with the radio's reason, and nothing changed.
    ask(&mut client, 2, Ask::Rate(5e5));
    let (status, why, _) = answer(&mut client, 2);
    assert_eq!(status, Status::Refused);
    assert!(why.contains("a rate under 1 Msps"), "{why}");
    // A stage by its level; a frame of a kind not known is passed over.
    client
        .write_all(&sdr::frame(0x7e, b"from the future"))
        .unwrap();
    ask(&mut client, 3, Ask::StageLevel(Stage::Lna, 2));
    assert_eq!(answer(&mut client, 3).0, Status::Done);
    let Message::State(now) = told(&mut client) else {
        panic!("a change is followed by the state");
    };
    assert_eq!(now.levels, [(Stage::Lna, 2)]);
    ask(&mut client, 4, Ask::StageLevel(Stage::Vga, 0));
    assert_eq!(answer(&mut client, 4).0, Status::Refused);

    // No samples until asked for, and the radio at rest meanwhile.
    assert_eq!(seen.lock().unwrap().stops, 0);
    ask(&mut client, 5, Ask::Stream(true));
    assert_eq!(answer(&mut client, 5).0, Status::Done);
    let (first, format, mut bytes) = samples(&mut client);
    assert_eq!((first, format), (0, Format::Cs8));
    let mut next = first + bytes.len() as u64 / 2;
    while bytes.len() < 50_000 {
        let (index, format, more) = samples(&mut client);
        assert_eq!((index, format), (next, Format::Cs8));
        next += more.len() as u64 / 2;
        bytes.extend(more);
    }
    assert!(bytes.iter().enumerate().all(|(k, &b)| b == k as u8));

    // Another format: the same samples, numbered on.
    ask(&mut client, 6, Ask::Format(Format::Cs16));
    let (mut index, mut format, mut more) = samples(&mut client);
    while format != Format::Cs16 {
        assert_eq!(index, next);
        next += more.len() as u64 / 2;
        (index, format, more) = samples(&mut client);
    }
    assert_eq!(index, next);
    assert_eq!(more[0], (2 * index) as u8, "the count goes on");
    assert!(in_order(&more));

    // Off again: the radio stops, the client stays.
    ask(&mut client, 7, Ask::Stream(false));
    assert_eq!(answer(&mut client, 7).0, Status::Done);
    for _ in 0..500 {
        if seen.lock().unwrap().stops == 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(seen.lock().unwrap().stops, 1);

    // A second client is told it does not control, and that what it
    // asks of the radio is not its to ask; its own stream is.
    let mut second = TcpStream::connect(addr).unwrap();
    sdr::hello(&mut second).unwrap();
    let Message::Radio(_) = told(&mut second) else {
        panic!("what the radio is comes first");
    };
    let Message::State(joined) = told(&mut second) else {
        panic!("how the radio is set comes second");
    };
    assert_eq!(
        (joined.freq_hz, &joined.levels[..]),
        (162.55e6, &[(Stage::Lna, 2)][..])
    );
    let listening = Message::Control {
        points: 0,
        controls: false,
    };
    assert_eq!(told(&mut second), listening);
    ask(&mut second, 1, Ask::Freq(1.0));
    assert_eq!(answer(&mut second, 1).0, Status::NotInControl);
    ask(&mut second, 2, Ask::Stream(true));
    assert_eq!(answer(&mut second, 2).0, Status::Done);
    let (index, format, bytes) = samples(&mut second);
    assert_eq!(format, Format::Cs8);
    assert_eq!(bytes[0], (2 * index) as u8);

    // What the first changes, the second hears; when the first goes,
    // the second is told the radio is its own.
    ask(&mut client, 8, Ask::Freq(99.5e6));
    assert_eq!(answer(&mut client, 8).0, Status::Done);
    let Message::State(heard) = told(&mut second) else {
        panic!("a change reaches every client");
    };
    assert_eq!(heard.freq_hz, 99.5e6);
    drop(client);
    assert_eq!(told(&mut second), standing);
    ask(&mut second, 3, Ask::Freq(88e6));
    assert_eq!(answer(&mut second, 3).0, Status::Done);
    drop(second);

    thread.join().unwrap();
    let mut calls = seen.lock().unwrap().calls.clone();
    calls.dedup();
    assert_eq!(
        calls,
        ["freq 162550000", "lna 2", "freq 99500000", "freq 88000000"]
    );
    let events = events.lock().unwrap();
    let protocols: Vec<Protocol> = events
        .iter()
        .filter_map(|e| match e {
            Event::Connected { protocol, .. } => Some(*protocol),
            _ => None,
        })
        .collect();
    assert_eq!(protocols, [Protocol::Sdr0, Protocol::Sdr0]);
    assert!(events.iter().any(
        |e| matches!(e, Event::Ignored(peer, Asked::Sdr(Ask::Freq(f))) if peer.id == 2 && *f == 1.0)
    ));
}

/// The two protocols on one port, at once: an `rtl_tcp` client and an
/// `SDR0` client hear the same samples, and what the one changes the
/// other is told.
#[test]
fn both_protocols_are_served_together() {
    let (radio, seen) = Counter::new();
    let server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let (events, thread) = serving(server);

    // It says nothing first: after the wait it is an rtl_tcp client.
    let mut plain = TcpStream::connect(addr).unwrap();
    assert_eq!(header(&mut plain).tuner, Tuner::R820T);
    let mut bytes = vec![0u8; 20_000];
    plain.read_exact(&mut bytes).unwrap();
    assert!(bytes.iter().enumerate().all(|(k, &b)| b == k as u8));

    let mut structured = TcpStream::connect(addr).unwrap();
    sdr::hello(&mut structured).unwrap();
    while told(&mut structured)
        != (Message::Control {
            points: 0,
            controls: false,
        })
    {}
    ask(&mut structured, 1, Ask::Format(Format::Cu8));
    ask(&mut structured, 2, Ask::Stream(true));
    assert_eq!(answer(&mut structured, 2).0, Status::Done);
    let (index, format, framed) = samples(&mut structured);
    assert_eq!(format, Format::Cu8);
    assert_eq!(framed[0], (2 * index) as u8, "the same stream, numbered");

    // The rtl_tcp client controls (it came first); the other hears of it.
    send_until_seen(
        &mut plain,
        Command::SetFreq(433_920_000),
        &seen,
        "freq 433920000",
    );
    loop {
        if let Message::State(state) = told(&mut structured) {
            assert_eq!(state.freq_hz, 433.92e6);
            break;
        }
    }
    drop((plain, structured));
    thread.join().unwrap();
    let story = story(&events.lock().unwrap());
    assert_eq!(story[..3], ["1 in", "1 controls", "2 in"]);
}

/// A key proved in `SDR0`: the challenge is a frame, the proof a
/// request with an answer, and the standing that comes of it is told.
#[cfg(feature = "auth")]
#[test]
fn a_key_is_proved_in_sdr0() {
    use sdr_net::auth::SecretKey;

    let (key, other) = (
        SecretKey::from_bytes(&[5; 32]),
        SecretKey::from_bytes(&[6; 32]),
    );
    let (radio, seen) = Counter::new();
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    server.authorized_keys(vec![key.public()]);
    let (events, thread) = serving(server);

    // Greeted: the radio, its state, the challenge, the standing.
    let greeted = |client: &mut TcpStream| {
        sdr::hello(client).unwrap();
        let (Message::Radio(_), Message::State(_)) = (told(client), told(client)) else {
            panic!("the radio and its state come first");
        };
        let Message::Challenge(challenge) = told(client) else {
            panic!("a server that holds keys sends a challenge");
        };
        let nobody = Message::Control {
            points: 0,
            controls: false,
        };
        assert_eq!(told(client), nobody);
        challenge
    };

    let mut stranger = TcpStream::connect(addr).unwrap();
    let asked = greeted(&mut stranger);
    ask(&mut stranger, 1, Ask::Freq(1.0));
    assert_eq!(answer(&mut stranger, 1).0, Status::NotInControl);
    ask(&mut stranger, 2, Ask::Prove(other.sign(&asked)));
    let (status, why, _) = answer(&mut stranger, 2);
    assert_eq!(status, Status::Refused);
    assert!(why.contains("no key held here"), "{why}");
    // One try.
    ask(&mut stranger, 3, Ask::Prove(key.sign(&asked)));
    let (status, why, _) = answer(&mut stranger, 3);
    assert_eq!(status, Status::Refused);
    assert!(why.contains("has been tried"), "{why}");

    let mut holder = TcpStream::connect(addr).unwrap();
    let asked = greeted(&mut holder);
    ask(&mut holder, 1, Ask::Prove(key.sign(&asked)));
    assert_eq!(answer(&mut holder, 1).0, Status::Done);
    let keeper = Message::Control {
        points: 4,
        controls: true,
    };
    assert_eq!(told(&mut holder), keeper);
    ask(&mut holder, 2, Ask::Freq(7.0));
    assert_eq!(answer(&mut holder, 2).0, Status::Done);

    drop((stranger, holder));
    thread.join().unwrap();
    assert_eq!(seen.lock().unwrap().calls, ["freq 7"]);
    assert_eq!(
        story(&events.lock().unwrap()),
        [
            "1 in",
            "1 unproven",
            "2 in",
            "2 proved, now Key",
            "2 controls",
            "1 out",
            "2 out",
            "idle"
        ]
    );
}

/// A client that sends a hello — the name `SDR` and any version — is
/// an `SDR0` client; one that sends none is an `rtl_tcp` client.
#[test]
fn a_hello_makes_an_sdr0_client_and_none_an_rtl_tcp_client() {
    let (radio, _seen) = Counter::new();
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    // Long enough that only a decision, never the wait, gets an answer.
    server.hello_wait(Duration::from_secs(30));
    let addr = server.local_addr().unwrap();
    let (events, thread) = serving(server);
    let connect = |opening: &[u8]| {
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        client.write_all(opening).unwrap();
        let mut answer = [0u8; 4];
        client.read_exact(&mut answer).unwrap();
        (client, answer)
    };

    // A hello, whichever version it names: answered with the version
    // spoken here, and the radio after it.
    let mut hellos = Vec::new();
    for opening in [b"SDR0", b"SDR1", b"SDR\0"] {
        let (mut client, answer) = connect(opening);
        assert_eq!(answer, *b"SDR0", "{opening:?}");
        assert!(matches!(told(&mut client), Message::Radio(_)));
        hellos.push(client);
    }
    // No hello, but a command: an rtl_tcp client, which gets `RTL0` and
    // its header.
    let (plain, answer) = connect(b"\x01\0\0\0\x07");
    assert_eq!(answer, *b"RTL0");
    // Neither a hello nor a command of rtl_tcp's — the name is all three
    // letters, and an HTTP request or a TLS handshake is no client at
    // all: closed, unanswered.
    for opening in [
        &b"SDX0\x09"[..],
        b"RTL0\x09",
        b"GET / HTTP/1.1\r\n\r\n",
        b"POST /\x01\0\0\0\x07",
        b"\x16\x03\x01\x02\0",
    ] {
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        client.write_all(opening).unwrap();
        let mut got = Vec::new();
        let _ = client.read_to_end(&mut got);
        assert!(got.is_empty(), "{opening:?} was answered: {got:?}");
    }

    drop((hellos, plain));
    thread.join().unwrap();
    let events = events.lock().unwrap();
    let protocols: Vec<Protocol> = events
        .iter()
        .filter_map(|e| match e {
            Event::Connected { protocol, .. } => Some(*protocol),
            _ => None,
        })
        .collect();
    assert_eq!(
        protocols,
        [
            Protocol::Sdr0,
            Protocol::Sdr0,
            Protocol::Sdr0,
            Protocol::RtlTcp
        ]
    );
    // Nothing those others sent was taken for a command.
    assert!(!events.iter().any(|e| matches!(e, Event::Applied(..))));
}

/// A client that asks without end and never reads costs the server a
/// bounded amount of memory and the other clients nothing.
#[test]
fn a_flood_of_requests_is_slowed_not_stored() {
    let (radio, _seen) = Counter::new();
    let server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let (events, thread) = serving(server);

    let mut honest = TcpStream::connect(addr).unwrap();
    sdr::hello(&mut honest).unwrap();
    ask(&mut honest, 1, Ask::Stream(true));
    assert_eq!(answer(&mut honest, 1).0, Status::Done);

    // Not in control: every request it sends earns a reply it will not
    // read.
    let mut flood = TcpStream::connect(addr).unwrap();
    sdr::hello(&mut flood).unwrap();
    flood
        .set_write_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let one = Request {
        id: 7,
        ask: Ask::Freq(1.0),
    }
    .to_bytes();
    let block: Vec<u8> = one
        .iter()
        .copied()
        .cycle()
        .take(one.len() * 5_000)
        .collect();
    let began = std::time::Instant::now();
    let mut sent = 0u64;
    while began.elapsed() < Duration::from_secs(3) {
        match flood.write(&block) {
            Ok(n) => sent += n as u64,
            // Its own socket is full: the server reads it no faster.
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
    // The server took what a client may ask in that time, not what this
    // one sent.
    let taken = ignored(&events, 2);
    assert!(taken <= 64 + 200 * 4, "{taken} requests were seen to");
    assert!(
        sent / one.len() as u64 > 10 * taken as u64,
        "sent {sent} bytes"
    );
    // And the honest client's samples came all the while, in order.
    let (mut next, _, _) = samples(&mut honest);
    let mut got = 0;
    while got < 200_000 {
        let (index, _, bytes) = samples(&mut honest);
        assert!(index >= next);
        next = index + bytes.len() as u64 / 2;
        got += bytes.len();
    }
    ask(&mut honest, 2, Ask::Stream(true));
    assert_eq!(
        answer(&mut honest, 2).0,
        Status::Done,
        "it is still answered"
    );
    drop((honest, flood));
    thread.join().unwrap();
}

/// The server has so many places. A newcomer without authority finding
/// them taken is turned away, or has the place of a client long idle;
/// one with authority always has a place.
#[test]
fn a_full_server_keeps_room_for_authority() {
    let (radio, seen) = Counter::new();
    let mut server = Server::bind(radio, "[::]:0").unwrap();
    let port = server.local_addr().unwrap().port();
    server.control_from(["127.0.0.1".parse().unwrap()]);
    server.max_clients(5); // two places for anyone, three kept
    server.hello_wait(Duration::from_millis(20));
    let (events, thread) = serving(server);
    let (trusted, elsewhere) = (("127.0.0.1", port), ("::1", port));
    let turned_away = |events: &Mutex<Vec<Event>>| {
        let events = events.lock().unwrap();
        events
            .iter()
            .filter(|e| matches!(e, Event::TurnedAway(_)))
            .count()
    };
    // A listener that reads: not idle.
    let listener = |to: (&str, u16)| {
        let mut c = TcpStream::connect(to).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let reader = c.try_clone().unwrap();
        thread::spawn(move || {
            let mut reader = reader;
            let mut b = [0u8; 4096];
            while matches!(reader.read(&mut b), Ok(n) if n > 0) {}
        });
        c.write_all(&Command::SetGain(1).to_bytes()).unwrap();
        c
    };
    let busy = [listener(elsewhere), listener(elsewhere)];
    wait_for_story(&events, &["1 in", "2 in"]);

    // The open places are taken by clients that are listening: a third
    // stranger is turned away, and is given nothing.
    let mut stranger = TcpStream::connect(elsewhere).unwrap();
    stranger
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut got = Vec::new();
    let _ = stranger.read_to_end(&mut got);
    assert!(got.is_empty());
    assert_eq!(turned_away(&events), 1);

    // The owner is not: three kept places, and it controls.
    if TcpStream::connect(trusted).is_err() {
        eprintln!("no listener for both families here: not run");
        return;
    }
    // (That look was itself a client, gone at once: it is waited out.)
    thread::sleep(Duration::from_millis(300));
    let mut owners: Vec<TcpStream> = (0..3).map(|_| listener(trusted)).collect();
    for _ in 0..500 {
        let told = story(&events.lock().unwrap());
        if told.iter().filter(|l| l.ends_with("in as Address")).count() == 3 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    send_until_seen(&mut owners[2], Command::SetFreq(7), &seen, "freq 7");
    // Full of busy clients now, and one more with authority comes: it
    // has the place of a client with no more authority than its own.
    let mut late = listener(trusted);
    send_until_seen(&mut late, Command::SetFreq(8), &seen, "freq 8");
    let evicted = events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, Event::Evicted(_)))
        .count();
    assert_eq!(evicted, 1);
    assert_eq!(turned_away(&events), 1);

    // Each listener's socket is also held by the thread reading it.
    for client in busy.iter().chain(&owners).chain([&late, &stranger]) {
        let _ = client.shutdown(std::net::Shutdown::Both);
    }
    thread.join().unwrap();
}

/// Setting keys, or addresses, restricts control whatever is in the
/// list: an empty one is a server nobody controls, not one anybody does.
#[test]
fn an_empty_list_of_addresses_is_nobody_not_anybody() {
    let (radio, seen) = Counter::new();
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    server.control_from([]);
    let (events, thread) = serving(server);

    let mut client = TcpStream::connect(addr).unwrap();
    sdr::hello(&mut client).unwrap();
    let nobody = Message::Control {
        points: 0,
        controls: false,
    };
    while told(&mut client) != nobody {}
    ask(&mut client, 1, Ask::Freq(5.0));
    assert_eq!(answer(&mut client, 1).0, Status::NotInControl);
    drop(client);
    thread.join().unwrap();
    assert!(seen.lock().unwrap().calls.is_empty());
    assert_eq!(story(&events.lock().unwrap()), ["1 in", "1 out", "idle"]);
}

/// The same of keys: a file with no Ed25519 key in it gives no one
/// control.
#[cfg(feature = "auth")]
#[test]
fn an_empty_list_of_keys_is_nobody_not_anybody() {
    let (radio, seen) = Counter::new();
    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let keys = sdr_net::auth::authorized_keys("ssh-rsa AAAAB3NzaC1yc2E someone@else\n").unwrap();
    assert!(keys.is_empty());
    server.authorized_keys(keys);
    let (_events, thread) = serving(server);

    let mut client = TcpStream::connect(addr).unwrap();
    sdr::hello(&mut client).unwrap();
    ask(&mut client, 1, Ask::Freq(5.0));
    assert_eq!(answer(&mut client, 1).0, Status::NotInControl);
    drop(client);
    thread.join().unwrap();
    assert!(seen.lock().unwrap().calls.is_empty());
}

/// No radio is handed a value that is not a number, or a frequency it
/// says it does not tune.
#[test]
fn values_that_are_no_values_are_refused() {
    let (radio, seen) = Counter::new();
    let server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let (_events, thread) = serving(server);

    let mut client = TcpStream::connect(addr).unwrap();
    sdr::hello(&mut client).unwrap();
    let mut id = 0;
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        for asked in [
            Ask::Freq(bad),
            Ask::Rate(bad),
            Ask::Gain(bad),
            Ask::Ppm(bad),
            Ask::Bandwidth(bad),
        ] {
            id += 1;
            ask(&mut client, id, asked);
            assert_eq!(answer(&mut client, id).0, Status::Refused, "{asked:?}");
        }
    }
    // The test radio tunes 1 Hz to 6 GHz.
    for asked in [
        Ask::Freq(0.5),
        Ask::Freq(-100e6),
        Ask::Freq(7e9),
        Ask::Rate(0.0),
        Ask::Rate(-2e6),
        Ask::Bandwidth(0.0),
    ] {
        id += 1;
        ask(&mut client, id, asked);
        assert_eq!(answer(&mut client, id).0, Status::Refused, "{asked:?}");
    }
    ask(&mut client, 99, Ask::Gain(-3.0));
    assert_eq!(answer(&mut client, 99).0, Status::Done);
    drop(client);
    thread.join().unwrap();
    assert_eq!(seen.lock().unwrap().calls, ["gain -3"]);
}
