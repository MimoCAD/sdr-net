//! `SDR0`: the protocol for a client that knows it is not talking to an
//! RTL-SDR — or does not care which radio it is.
//!
//! A client that opens with a hello — four bytes, the name `SDR`
//! ([`TAG`]) and a version — is this protocol's, and is answered with
//! [`MAGIC`]; one that opens with no hello is an `rtl_tcp` client
//! ([`crate::rtl`]). After
//! the magic, each way, everything is a frame:
//!
//! ```text
//! kind: u8 | length: u32 | payload: length bytes
//! ```
//!
//! Integers are big-endian (as `rtl_tcp`'s), frequencies, rates and
//! gains `f64` (IEEE 754, big-endian), strings a `u16` length and UTF-8.
//! A frame of a kind not known is passed over by its length, so the
//! protocol can grow.
//!
//! What `rtl_tcp` cannot say and this does:
//!
//! - **what the radio is** ([`Message::Radio`]): its kind, its ranges,
//!   its gain stages with every level of each in dB;
//! - **how it is set** ([`Message::State`]), at the start and after
//!   every change, whoever made it;
//! - **an answer to every request** ([`Message::Reply`]): done, refused
//!   and why, or not this client's to ask;
//! - **who controls** ([`Message::Control`]);
//! - **samples at the radio's own width** ([`Format`]), each frame
//!   numbered by its first sample, so a client sees what it missed —
//!   and only once it asks ([`Ask::Stream`]), so a client can set the
//!   radio without taking a stream it does not want.
//!
//! The server's first frames are `Radio`, `State`, a [`Message::Challenge`]
//! if it holds keys, and `Control`.

#[cfg(feature = "std")]
pub(crate) mod server;

use alloc::string::String;
use alloc::vec::Vec;

use crate::Result;
use crate::radio::{
    Info, Iq, Kind, Radio, Stage, StageInfo, State, finite, off_is_done, positive, tunable,
    unsupported,
};

/// The protocol's name: the first three bytes of a client's hello. A
/// client that opens with them is this protocol's, whatever follows.
pub const TAG: [u8; 3] = *b"SDR";

/// The version spoken here: the hello's fourth byte, the character `0`
/// (0x30).
pub const VERSION: u8 = b'0';

/// The hello: the name and the version. A client sends it first; a
/// server answers with its own — the version *it* speaks, whichever the
/// client named — so a client that hears another version than it sent
/// knows what it has reached.
pub const MAGIC: [u8; 4] = *b"SDR0";

/// A frame's kind and length.
pub const FRAME_HEADER: usize = 5;

/// The longest payload a server takes from a client.
pub const MAX_REQUEST: usize = 1024;

/// The longest payload a client need take from a server.
pub const MAX_MESSAGE: usize = 16 << 20;

/// What a server holding keys asks a client to sign: 32 bytes never
/// sent before. The client that signs them ([`Challenge::message`]) with
/// a key the server was given has that key's authority for as long as it
/// stays connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Challenge {
    pub nonce: [u8; 32],
}

impl Challenge {
    /// The length of [`Challenge::message`].
    pub const MESSAGE_LEN: usize = 48;

    /// What is signed (Ed25519, as it is, no prehash): a context no other
    /// use of the key signs, then the nonce.
    pub fn message(&self) -> [u8; Self::MESSAGE_LEN] {
        let mut m = [0u8; Self::MESSAGE_LEN];
        m[..16].copy_from_slice(b"sdr-net control\0");
        m[16..].copy_from_slice(&self.nonce);
        m
    }
}

/// How samples are put in [`Message::Samples`]: I then Q, each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Format {
    /// Unsigned 8-bit, 128 the zero (`rtl_tcp`'s, an RTL-SDR's own).
    Cu8 = 0,
    /// Signed 8-bit (a HackRF's own).
    Cs8 = 1,
    /// Signed 16-bit, little-endian, full scale ±32768 (a USRP's
    /// samples as UHD delivers them, all 16 bits in use; an 8-bit radio's
    /// with the low byte zero).
    Cs16 = 2,
}

impl Format {
    pub const ALL: [Format; 3] = [Format::Cu8, Format::Cs8, Format::Cs16];

    pub fn from_u8(v: u8) -> Option<Format> {
        Format::ALL.into_iter().find(|f| *f as u8 == v)
    }

    pub fn bytes_per_sample(self) -> usize {
        match self {
            Format::Cu8 | Format::Cs8 => 2,
            Format::Cs16 => 4,
        }
    }

    /// The narrowest format that loses nothing of a radio with this many
    /// bits: what a client gets until it asks for another.
    pub fn native(bits: u8) -> Format {
        if bits > 8 { Format::Cs16 } else { Format::Cs8 }
    }

    /// Samples as this format's bytes, added to `out`. The 8-bit formats
    /// keep the top 8 bits.
    pub fn encode(self, samples: &[Iq], out: &mut Vec<u8>) {
        out.reserve(samples.len() * self.bytes_per_sample());
        match self {
            Format::Cu8 => out.extend(
                samples
                    .iter()
                    .flat_map(|s| [(s.i >> 8) as u8 ^ 0x80, (s.q >> 8) as u8 ^ 0x80]),
            ),
            Format::Cs8 => out.extend(
                samples
                    .iter()
                    .flat_map(|s| [(s.i >> 8) as u8, (s.q >> 8) as u8]),
            ),
            Format::Cs16 => out.extend(samples.iter().flat_map(|s| {
                let (i, q) = (s.i.to_le_bytes(), s.q.to_le_bytes());
                [i[0], i[1], q[0], q[1]]
            })),
        }
    }

    /// This format's bytes as samples (a trailing part of one is left).
    pub fn decode(self, bytes: &[u8]) -> Vec<Iq> {
        let wide = |b: u8| ((b as i8) as i16) << 8;
        match self {
            Format::Cu8 => bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&[i, q]| Iq {
                    i: wide(i ^ 0x80),
                    q: wide(q ^ 0x80),
                })
                .collect(),
            Format::Cs8 => bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&[i, q]| Iq {
                    i: wide(i),
                    q: wide(q),
                })
                .collect(),
            Format::Cs16 => bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&[i0, i1, q0, q1]| Iq {
                    i: i16::from_le_bytes([i0, i1]),
                    q: i16::from_le_bytes([q0, q1]),
                })
                .collect(),
        }
    }
}

/// What became of a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    /// Done.
    Done = 0,
    /// The radio (or the server) would not; the message says why.
    Refused = 1,
    /// Another client controls the radio, or none may.
    NotInControl = 2,
}

/// What a client asks.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ask {
    /// 0x10: the centre frequency, Hz.
    Freq(f64),
    /// 0x11: the sample rate, samples per second.
    Rate(f64),
    /// 0x12: overall gain, dB, as the radio counts it.
    Gain(f64),
    /// 0x13: one gain stage to one of its levels.
    StageLevel(Stage, u16),
    /// 0x14: the tuner's own gain control, on or off.
    AutoGain(bool),
    /// 0x15: the digital AGC, on or off.
    Agc(bool),
    /// 0x16: the reference's error, ppm.
    Ppm(f64),
    /// 0x17: antenna-port power, on or off.
    BiasTee(bool),
    /// 0x18: the analog filter's bandwidth, Hz.
    Bandwidth(f64),
    /// 0x20: samples to this client, on or off (off at first). Any
    /// client may.
    Stream(bool),
    /// 0x21: this client's sample format. Any client may.
    Format(Format),
    /// 0x22: the signature of the server's [`Message::Challenge`]. A
    /// connection has one try.
    Prove([u8; 64]),
}

impl Ask {
    /// Whether it changes the radio — and so is the controlling
    /// client's alone to ask.
    pub fn changes_radio(&self) -> bool {
        !matches!(self, Ask::Stream(_) | Ask::Format(_) | Ask::Prove(_))
    }

    fn kind(&self) -> u8 {
        match self {
            Ask::Freq(_) => 0x10,
            Ask::Rate(_) => 0x11,
            Ask::Gain(_) => 0x12,
            Ask::StageLevel(..) => 0x13,
            Ask::AutoGain(_) => 0x14,
            Ask::Agc(_) => 0x15,
            Ask::Ppm(_) => 0x16,
            Ask::BiasTee(_) => 0x17,
            Ask::Bandwidth(_) => 0x18,
            Ask::Stream(_) => 0x20,
            Ask::Format(_) => 0x21,
            Ask::Prove(_) => 0x22,
        }
    }
}

/// A client's frame: what it asks, under a number of its choosing that
/// the [`Message::Reply`] carries back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Request {
    pub id: u32,
    pub ask: Ask,
}

impl Request {
    /// The frame, whole.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut p = Vec::new();
        put_u32(&mut p, self.id);
        match self.ask {
            Ask::Freq(v) | Ask::Rate(v) | Ask::Gain(v) | Ask::Ppm(v) | Ask::Bandwidth(v) => {
                put_f64(&mut p, v)
            }
            Ask::StageLevel(stage, level) => {
                p.push(stage.index() as u8);
                put_u16(&mut p, level);
            }
            Ask::AutoGain(on) | Ask::Agc(on) | Ask::BiasTee(on) | Ask::Stream(on) => {
                p.push(on as u8)
            }
            Ask::Format(format) => p.push(format as u8),
            Ask::Prove(signature) => p.extend_from_slice(&signature),
        }
        frame(self.ask.kind(), &p)
    }

    /// A frame's payload as the request of that kind; `None` for a kind
    /// not known or a payload that is not one.
    pub fn parse(kind: u8, payload: &[u8]) -> Option<Request> {
        let mut r = Reader(payload);
        let id = r.u32()?;
        let ask = match kind {
            0x10 => Ask::Freq(r.f64()?),
            0x11 => Ask::Rate(r.f64()?),
            0x12 => Ask::Gain(r.f64()?),
            0x13 => Ask::StageLevel(r.stage()?, r.u16()?),
            0x14 => Ask::AutoGain(r.u8()? != 0),
            0x15 => Ask::Agc(r.u8()? != 0),
            0x16 => Ask::Ppm(r.f64()?),
            0x17 => Ask::BiasTee(r.u8()? != 0),
            0x18 => Ask::Bandwidth(r.f64()?),
            0x20 => Ask::Stream(r.u8()? != 0),
            0x21 => Ask::Format(Format::from_u8(r.u8()?)?),
            0x22 => Ask::Prove(r.bytes(64)?.try_into().ok()?),
            _ => return None,
        };
        Some(Request { id, ask })
    }
}

/// A server's frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Message {
    /// 0x01: what the radio is and can do. First, once.
    Radio(Info),
    /// 0x02: how the radio is set: at the start, and after every change
    /// (the samples after it are under it).
    State(State),
    /// 0x03: samples. `index` counts the first of them among all the
    /// server has read from the radio: where a frame's is more than the
    /// one before it left off, that many were lost to this client.
    Samples {
        index: u64,
        format: Format,
        data: Vec<u8>,
    },
    /// 0x04: what became of the request of that number.
    Reply {
        id: u32,
        status: Status,
        message: String,
    },
    /// 0x05: this client's standing: its authority in points (0: none;
    /// `crate::Authority::points`) and whether it controls the radio. At
    /// the start, and whenever either changes.
    Control { points: u8, controls: bool },
    /// 0x06: the server holds keys; a client that holds one answers with
    /// [`Ask::Prove`].
    Challenge(Challenge),
}

impl Message {
    fn kind(&self) -> u8 {
        match self {
            Message::Radio(_) => 0x01,
            Message::State(_) => 0x02,
            Message::Samples { .. } => 0x03,
            Message::Reply { .. } => 0x04,
            Message::Control { .. } => 0x05,
            Message::Challenge(_) => 0x06,
        }
    }

    /// The frame, whole.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut p = Vec::new();
        match self {
            Message::Radio(info) => {
                p.push(info.kind as u8);
                p.push(info.native_bits);
                for v in [info.freq_range_hz, info.rate_range_sps] {
                    put_f64(&mut p, v.0);
                    put_f64(&mut p, v.1);
                }
                put_str(&mut p, &info.label);
                p.push(info.stages.len() as u8);
                for stage in &info.stages {
                    p.push(stage.stage.index() as u8);
                    put_u16(&mut p, stage.levels_db.len() as u16);
                    stage.levels_db.iter().for_each(|&db| put_f64(&mut p, db));
                }
            }
            Message::State(state) => {
                for v in [state.freq_hz, state.rate_sps, state.gain_db] {
                    put_f64(&mut p, v);
                }
                p.push(state.levels.len() as u8);
                for &(stage, level) in &state.levels {
                    p.push(stage.index() as u8);
                    put_u16(&mut p, level);
                }
            }
            Message::Samples {
                index,
                format,
                data,
            } => {
                p.extend_from_slice(&index.to_be_bytes());
                p.push(*format as u8);
                p.extend_from_slice(data);
            }
            Message::Reply {
                id,
                status,
                message,
            } => {
                put_u32(&mut p, *id);
                p.push(*status as u8);
                put_str(&mut p, message);
            }
            Message::Control { points, controls } => p.extend([*points, *controls as u8]),
            Message::Challenge(challenge) => p.extend_from_slice(&challenge.nonce),
        }
        frame(self.kind(), &p)
    }

    /// A frame's payload as the message of that kind; `None` for a kind
    /// not known (pass it over) or a payload that is not one.
    pub fn parse(kind: u8, payload: &[u8]) -> Option<Message> {
        let mut r = Reader(payload);
        Some(match kind {
            0x01 => {
                let kind = Kind::from_u8(r.u8()?);
                let native_bits = r.u8()?;
                let freq_range_hz = (r.f64()?, r.f64()?);
                let rate_range_sps = (r.f64()?, r.f64()?);
                let label = r.str()?;
                let mut stages = Vec::new();
                for _ in 0..r.u8()? {
                    let stage = r.stage()?;
                    let mut levels_db = Vec::new();
                    for _ in 0..r.u16()? {
                        levels_db.push(r.f64()?);
                    }
                    stages.push(StageInfo { stage, levels_db });
                }
                Message::Radio(Info {
                    kind,
                    label,
                    native_bits,
                    freq_range_hz,
                    rate_range_sps,
                    stages,
                })
            }
            0x02 => {
                let (freq_hz, rate_sps, gain_db) = (r.f64()?, r.f64()?, r.f64()?);
                let mut levels = Vec::new();
                for _ in 0..r.u8()? {
                    levels.push((r.stage()?, r.u16()?));
                }
                Message::State(State {
                    freq_hz,
                    rate_sps,
                    gain_db,
                    levels,
                })
            }
            0x03 => Message::Samples {
                index: u64::from_be_bytes(r.bytes(8)?.try_into().ok()?),
                format: Format::from_u8(r.u8()?)?,
                data: r.0.to_vec(),
            },
            0x04 => Message::Reply {
                id: r.u32()?,
                status: match r.u8()? {
                    0 => Status::Done,
                    2 => Status::NotInControl,
                    _ => Status::Refused,
                },
                message: r.str()?,
            },
            0x05 => Message::Control {
                points: r.u8()?,
                controls: r.u8()? != 0,
            },
            0x06 => Message::Challenge(Challenge {
                nonce: r.bytes(32)?.try_into().ok()?,
            }),
            _ => return None,
        })
    }
}

/// A frame: its kind, its payload's length, its payload.
pub fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(FRAME_HEADER + payload.len());
    f.push(kind);
    put_u32(&mut f, payload.len() as u32);
    f.extend_from_slice(payload);
    f
}

/// A frame's header as its kind and its payload's length.
pub fn frame_header(header: [u8; FRAME_HEADER]) -> (u8, usize) {
    let [kind, a, b, c, d] = header;
    (kind, u32::from_be_bytes([a, b, c, d]) as usize)
}

/// A [`Message::Samples`] frame straight from samples.
pub fn samples_frame(index: u64, format: Format, samples: &[Iq]) -> Vec<u8> {
    let len = 9 + samples.len() * format.bytes_per_sample();
    let mut f = Vec::with_capacity(FRAME_HEADER + len);
    f.push(0x03);
    put_u32(&mut f, len as u32);
    f.extend_from_slice(&index.to_be_bytes());
    f.push(format as u8);
    format.encode(samples, &mut f);
    f
}

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_be_bytes());
}

fn put_f64(out: &mut Vec<u8>, v: f64) {
    out.extend_from_slice(&v.to_be_bytes());
}

/// A string behind its length, cut (at a character) to what the length
/// can say.
fn put_str(out: &mut Vec<u8>, s: &str) {
    let mut end = s.len().min(u16::MAX as usize);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    put_u16(out, end as u16);
    out.extend_from_slice(&s.as_bytes()[..end]);
}

/// A payload, read from its front.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.bytes(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.bytes(4)?.try_into().ok()?))
    }

    fn f64(&mut self) -> Option<f64> {
        Some(f64::from_be_bytes(self.bytes(8)?.try_into().ok()?))
    }

    fn str(&mut self) -> Option<String> {
        let len = self.u16()? as usize;
        String::from_utf8(self.bytes(len)?.to_vec()).ok()
    }

    fn stage(&mut self) -> Option<Stage> {
        Stage::ALL.get(self.u8()? as usize).copied()
    }
}

/// One request to the radio.
/// What is asked of the server rather than the radio ([`Ask::Stream`],
/// [`Ask::Format`], [`Ask::Prove`]) is refused here.
pub fn apply<R: Radio + ?Sized>(radio: &mut R, ask: &Ask) -> Result<()> {
    match *ask {
        Ask::Freq(hz) => radio.set_freq(tunable(radio, hz)?),
        Ask::Rate(sps) => radio.set_rate(positive("sample rate", sps)?),
        Ask::Gain(db) => radio.set_gain(finite("gain", db)?),
        Ask::StageLevel(stage, level) => radio.set_stage_level(stage, level),
        Ask::AutoGain(on) => off_is_done(on, radio.set_auto_gain(on)),
        Ask::Agc(on) => off_is_done(on, radio.set_agc(on)),
        Ask::Ppm(ppm) => radio.set_ppm(finite("correction", ppm)?),
        Ask::BiasTee(on) => radio.set_bias_tee(on),
        Ask::Bandwidth(hz) => radio.set_bandwidth(positive("bandwidth", hz)?),
        Ask::Stream(_) | Ask::Format(_) | Ask::Prove(_) => {
            Err(unsupported("a request of the server, not of the radio"))
        }
    }
}

/// For a client: say hello and hear it back. An error of `InvalidData`
/// is a server that does not speak this: another version of `SDR`, or
/// not `SDR` at all (an `rtl_tcp` server answers `RTL0`, or nothing).
#[cfg(feature = "std")]
pub fn hello<S: std::io::Read + std::io::Write + ?Sized>(server: &mut S) -> std::io::Result<()> {
    server.write_all(&MAGIC)?;
    let mut answer = [0u8; 4];
    server.read_exact(&mut answer)?;
    let why = match answer {
        MAGIC => return Ok(()),
        [s, d, r, version] if [s, d, r] == TAG => alloc::format!(
            "the server speaks SDR version {:?}, not {:?}",
            version as char,
            VERSION as char
        ),
        _ => "the server does not speak SDR0".into(),
    };
    Err(std::io::Error::new(std::io::ErrorKind::InvalidData, why))
}

/// For a client: the next message, frames of a kind not known passed
/// over.
#[cfg(feature = "std")]
pub fn read_message<S: std::io::Read + ?Sized>(server: &mut S) -> std::io::Result<Message> {
    loop {
        let mut header = [0u8; FRAME_HEADER];
        server.read_exact(&mut header)?;
        let (kind, len) = frame_header(header);
        if len > MAX_MESSAGE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "a frame longer than any the protocol has",
            ));
        }
        let mut payload = alloc::vec![0u8; len];
        server.read_exact(&mut payload)?;
        if let Some(message) = Message::parse(kind, &payload) {
            return Ok(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn through(message: Message) {
        let bytes = message.to_bytes();
        let (kind, len) = frame_header(bytes[..FRAME_HEADER].try_into().unwrap());
        assert_eq!(len, bytes.len() - FRAME_HEADER);
        assert_eq!(Message::parse(kind, &bytes[FRAME_HEADER..]), Some(message));
    }

    #[test]
    fn every_message_survives_its_frame() {
        through(Message::Radio(Info {
            kind: Kind::HackRf,
            label: "HackRF One 0000…a1b2".into(),
            native_bits: 8,
            freq_range_hz: (1e6, 6e9),
            rate_range_sps: (1e6, 20e6),
            stages: vec![
                StageInfo {
                    stage: Stage::Amp,
                    levels_db: vec![0.0, 14.0],
                },
                StageInfo {
                    stage: Stage::Lna,
                    levels_db: vec![0.0, 8.0, 16.0, 24.0, 32.0, 40.0],
                },
            ],
        }));
        through(Message::State(State {
            freq_hz: 162.55e6,
            rate_sps: 2.048e6,
            gain_db: 48.0,
            levels: vec![(Stage::Lna, 5), (Stage::Vga, 4)],
        }));
        through(Message::Samples {
            index: 1 << 40,
            format: Format::Cs16,
            data: vec![1, 2, 3, 4],
        });
        through(Message::Reply {
            id: 7,
            status: Status::Refused,
            message: "a rate under 1 Msps".into(),
        });
        through(Message::Control {
            points: 5,
            controls: true,
        });
        let challenge = Challenge { nonce: [9; 32] };
        assert_eq!(&challenge.message()[..16], b"sdr-net control\0");
        assert_eq!(challenge.message()[16..], challenge.nonce);
        through(Message::Challenge(challenge));
        assert_eq!(Message::parse(0x7f, &[1, 2, 3]), None);
        assert_eq!(Message::parse(0x05, &[1]), None);
    }

    #[test]
    fn every_request_survives_its_frame() {
        let asks = [
            Ask::Freq(100e6),
            Ask::Rate(2.4e6),
            Ask::Gain(20.5),
            Ask::StageLevel(Stage::Vga, 31),
            Ask::AutoGain(true),
            Ask::Agc(false),
            Ask::Ppm(-1.5),
            Ask::BiasTee(true),
            Ask::Bandwidth(1.75e6),
            Ask::Stream(true),
            Ask::Format(Format::Cs16),
            Ask::Prove([3; 64]),
        ];
        for (id, ask) in asks.into_iter().enumerate() {
            let request = Request { id: id as u32, ask };
            let bytes = request.to_bytes();
            let (kind, len) = frame_header(bytes[..FRAME_HEADER].try_into().unwrap());
            assert_eq!(len, bytes.len() - FRAME_HEADER);
            assert!(len <= MAX_REQUEST);
            assert_eq!(Request::parse(kind, &bytes[FRAME_HEADER..]), Some(request));
        }
        assert!(Ask::Freq(1.0).changes_radio() && !Ask::Stream(true).changes_radio());
        assert_eq!(Request::parse(0x10, &[0, 0, 0, 1]), None);
    }

    /// A frame is its kind, its length in four bytes, its payload.
    #[test]
    fn a_frame_is_kind_length_payload() {
        assert_eq!(frame(0x05, &[4, 1]), [0x05, 0, 0, 0, 2, 4, 1]);
        let request = Request {
            id: 0x0102_0304,
            ask: Ask::Stream(true),
        };
        assert_eq!(request.to_bytes(), [0x20, 0, 0, 0, 5, 1, 2, 3, 4, 1]);
    }

    #[test]
    fn samples_keep_what_each_format_can() {
        // An 8-bit radio's samples, as the drivers widen them.
        let eight: Vec<Iq> = (0..=255u8)
            .map(|b| Iq {
                i: (b as i16 - 128) << 8,
                q: ((b ^ 0x5a) as i16 - 128) << 8,
            })
            .collect();
        for format in Format::ALL {
            let mut bytes = Vec::new();
            format.encode(&eight, &mut bytes);
            assert_eq!(bytes.len(), eight.len() * format.bytes_per_sample());
            assert_eq!(format.decode(&bytes), eight, "{format:?}");
        }
        let mut cu8 = Vec::new();
        Format::Cu8.encode(&eight, &mut cu8);
        assert!(
            cu8.as_chunks::<2>()
                .0
                .iter()
                .enumerate()
                .all(|(k, p)| *p == [k as u8, k as u8 ^ 0x5a])
        );

        // 16 bits whole in cs16, their top 8 in the others.
        let wide = [
            Iq {
                i: 0x1234,
                q: -0x1234,
            },
            Iq {
                i: i16::MAX,
                q: i16::MIN,
            },
        ];
        let mut bytes = Vec::new();
        Format::Cs16.encode(&wide, &mut bytes);
        assert_eq!(bytes, [0x34, 0x12, 0xcc, 0xed, 0xff, 0x7f, 0x00, 0x80]);
        assert_eq!(Format::Cs16.decode(&bytes), wide);
        bytes.clear();
        Format::Cs8.encode(&wide, &mut bytes);
        assert_eq!(bytes, [0x12, 0xed, 0x7f, 0x80]);
        bytes.clear();
        Format::Cu8.encode(&wide, &mut bytes);
        assert_eq!(bytes, [0x92, 0x6d, 0xff, 0x00]);
        assert_eq!(
            samples_frame(3, Format::Cs8, &wide)[..14],
            [3, 0, 0, 0, 13, 0, 0, 0, 0, 0, 0, 0, 3, 1]
        );
        assert_eq!(
            (Format::native(8), Format::native(12)),
            (Format::Cs8, Format::Cs16)
        );
    }
}
