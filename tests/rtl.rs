//! End to end on sdr-rtl's simulated dongle: a client's bytes are the
//! dongle's, through the driver, the stream and the socket.
#![cfg(feature = "rtl")]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::thread;

use sdr_core::block_on;
use sdr_net::rtl::R820T_GAINS_DB;
use sdr_net::sdr::{self, Ask, Format, Message, Request, Status};
use sdr_net::{Asked, Command, DriverRadio, Event, Header, Kind, Radio, Server, Stage, Tuner};
use sdr_rtl::fake::{self, FakeRtl};

/// The fake's sample k is I = k mod 256, Q = I ^ 0x5A: every pair is a
/// sample, and each follows the one before unless the stream broke there.
fn breaks_in(bytes: &[u8]) -> usize {
    let (pairs, _) = bytes.as_chunks::<2>();
    assert!(pairs.iter().all(|p| p[1] == p[0] ^ 0x5A), "I/Q pairing");
    pairs
        .windows(2)
        .filter(|w| w[1][0] != w[0][0].wrapping_add(1))
        .count()
}

#[test]
fn a_dongle_is_served_through_retunes_and_a_rate_change() {
    let dongle = FakeRtl::new();
    let rtl = block_on(sdr_rtl::Rtl::open_transport(dongle.clone(), fake::label())).expect("open");
    let mut radio = DriverRadio::new(sdr_driver::Device::Rtl(rtl));
    assert_eq!(radio.label(), fake::label());
    radio.set_rate(2.048e6).unwrap();
    radio.set_freq(100e6).unwrap();

    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let serving = thread::spawn(move || {
        let mut events = Vec::new();
        let stopped = server.serve_until_idle(&mut |e| events.push(e)).unwrap();
        (stopped, events)
    });

    let mut client = TcpStream::connect(addr).unwrap();
    let mut h = [0u8; Header::LEN];
    client.read_exact(&mut h).unwrap();
    assert_eq!(
        Header::parse(h),
        Some(Header {
            tuner: Tuner::R820T,
            gain_count: R820T_GAINS_DB.len() as u32
        })
    );

    // Untouched, the stream is the dongle's bytes whole.
    let mut bytes = vec![0u8; 400_000];
    client.read_exact(&mut bytes).unwrap();
    assert_eq!(breaks_in(&bytes), 0);

    // A retune and a gain change pause the dongle; a rate change ends
    // the stream and starts another. Samples flow after each.
    for command in [
        Command::SetFreq(162_550_000),
        Command::SetGainIndex(20),
        Command::SetSampleRate(2_400_000),
        Command::SetGainMode { manual: false },
        Command::SetFreqCorrection(2),
        Command::SetBiasTee(true),
    ] {
        client.write_all(&command.to_bytes()).unwrap();
        client.read_exact(&mut bytes).unwrap();
    }
    drop(client);

    let (stopped, events) = serving.join().unwrap();
    let session = events
        .iter()
        .find_map(|e| match e {
            Event::Disconnected(_, session) => Some(*session),
            _ => None,
        })
        .expect("the client left");
    assert!(session.sent_bytes >= 7 * 400_000, "{session:?}");
    assert_eq!(session.dropped_bytes, 0);
    assert_eq!(stopped.lost, 0);
    assert!(stopped.samples * 2 >= session.sent_bytes);
    let applied: Vec<Command> = events
        .iter()
        .filter_map(|e| match e {
            Event::Applied(_, Asked::Rtl(c)) => Some(*c),
            _ => None,
        })
        .collect();
    assert_eq!(
        applied,
        [
            Command::SetFreq(162_550_000),
            Command::SetGainIndex(20),
            Command::SetSampleRate(2_400_000),
            Command::SetGainMode { manual: false },
            Command::SetFreqCorrection(2),
        ]
    );
    // sdr-rtl refuses the bias tee (its polarity is unmeasured).
    assert!(events.iter().any(|e| matches!(
        e,
        Event::Refused(_, Asked::Rtl(Command::SetBiasTee(true)), _)
    )));
}

/// The same dongle in `SDR0`: it is said to be what it is, its stages
/// can be set one by one, and its samples come whole and numbered.
#[test]
fn a_dongle_is_described_and_served_in_sdr0() {
    let dongle = FakeRtl::new();
    let rtl = block_on(sdr_rtl::Rtl::open_transport(dongle.clone(), fake::label())).expect("open");
    let mut radio = DriverRadio::new(sdr_driver::Device::Rtl(rtl));
    radio.set_rate(2.048e6).unwrap();
    radio.set_freq(100e6).unwrap();

    let mut server = Server::bind(radio, "127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let serving = thread::spawn(move || server.serve_until_idle(&mut |_| {}).unwrap());

    let mut client = TcpStream::connect(addr).unwrap();
    sdr::hello(&mut client).unwrap();
    let Message::Radio(info) = sdr::read_message(&mut client).unwrap() else {
        panic!("what the radio is comes first");
    };
    assert_eq!((info.kind, info.native_bits), (Kind::RtlSdr, 8));
    assert_eq!(info.label, fake::label());
    assert_eq!(info.freq_range_hz, sdr_rtl::RF_RANGE_HZ);
    let stages: Vec<(Stage, usize)> = info
        .stages
        .iter()
        .map(|s| (s.stage, s.levels_db.len()))
        .collect();
    assert_eq!(
        stages,
        [(Stage::Lna, 16), (Stage::Mixer, 16), (Stage::Vga, 16)]
    );
    let Message::State(opened) = sdr::read_message(&mut client).unwrap() else {
        panic!("how the radio is set comes second");
    };
    assert!((opened.rate_sps - 2.048e6).abs() < 1.0, "{opened:?}");
    assert!((opened.freq_hz - 100e6).abs() < 1e3, "{opened:?}");
    assert_eq!(opened.levels.len(), 3);

    // Idle, a stage takes its level at once; the state says so.
    let ask = |client: &mut TcpStream, id: u32, ask: Ask| {
        client.write_all(&Request { id, ask }.to_bytes()).unwrap();
        loop {
            if let Message::Reply { id: of, status, .. } = sdr::read_message(client).unwrap()
                && of == id
            {
                return status;
            }
        }
    };
    assert_eq!(
        ask(&mut client, 1, Ask::StageLevel(Stage::Vga, 3)),
        Status::Done
    );
    let Message::State(now) = sdr::read_message(&mut client).unwrap() else {
        panic!("a change is followed by the state");
    };
    assert!(now.levels.contains(&(Stage::Vga, 3)), "{now:?}");
    assert_eq!(
        ask(&mut client, 2, Ask::StageLevel(Stage::Amp, 1)),
        Status::Refused
    );

    // Its samples, as it sent them (signed here, the same bits).
    assert_eq!(ask(&mut client, 3, Ask::Stream(true)), Status::Done);
    let (mut bytes, mut next) = (Vec::new(), None);
    while bytes.len() < 400_000 {
        if let Message::Samples {
            index,
            format,
            data,
        } = sdr::read_message(&mut client).unwrap()
        {
            assert_eq!(format, Format::Cs8);
            assert_eq!(index, next.unwrap_or(index), "no sample missed");
            next = Some(index + data.len() as u64 / 2);
            bytes.extend(data.iter().map(|b| b ^ 0x80));
        }
    }
    assert_eq!(breaks_in(&bytes), 0);
    drop(client);
    assert_eq!(serving.join().unwrap().lost, 0);
}
