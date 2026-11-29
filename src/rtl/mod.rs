//! `rtl_tcp`, the protocol every SDR program already speaks: the
//! compatibility side of the server. What a client that opens with
//! anything but `SDR0` is spoken to in ([`crate::sdr`] is the other).
//!
//! Server to client: [`Header`] once (12 bytes), then samples without
//! framing — unsigned 8-bit I then Q, 128 the zero. Client to server:
//! [`Command`]s, 5 bytes each (an opcode and a big-endian `u32`).
//!
//! One addition, which a client that does not know it survives: a server
//! holding keys sends a [`Challenge`] ([`challenge_bytes`], 40 bytes)
//! between the header and the samples, and a client holding one answers
//! with its signature in sixteen [`Command::Proof`]s ([`proof`]). To a plain `rtl_tcp` client the challenge
//! is twenty samples of noise; to a plain `rtl_tcp` server the proof is
//! sixteen commands it does not know.

#[cfg(feature = "std")]
pub(crate) mod server;

use alloc::format;

use crate::Result;
use crate::radio::{Radio, off_is_done, positive, tunable, unsupported};
use crate::sdr::Challenge;

/// The port `rtl_tcp` listens on.
pub const DEFAULT_PORT: u16 = 1234;

/// The header's first four bytes, the last the character `0` (0x30).
pub const MAGIC: [u8; 4] = *b"RTL0";

/// librtlsdr's gain table for the R820T, dB: what a client that knows the
/// tuner type expects [`Command::SetGainIndex`] to index.
pub const R820T_GAINS_DB: [f64; 29] = [
    0.0, 0.9, 1.4, 2.7, 3.7, 7.7, 8.7, 12.5, 14.4, 15.7, 16.6, 19.7, 20.7, 22.9, 25.4, 28.0, 29.7,
    32.8, 33.8, 36.4, 37.2, 38.6, 40.2, 42.1, 43.4, 43.9, 44.5, 48.0, 49.6,
];

/// The mark a [`Challenge`] starts with in an `rtl_tcp` stream. Without
/// it the bytes after the header are samples: the server holds no keys.
pub const CHALLENGE_MAGIC: [u8; 8] = *b"sdr-net\x01";

/// A [`Challenge`] in an `rtl_tcp` stream: the mark, then the nonce.
pub const CHALLENGE_LEN: usize = 40;

/// How many [`Command::Proof`]s carry the 64-byte signature.
pub const PROOF_COMMANDS: usize = 16;

/// A challenge as a server holding keys sends it after the [`Header`].
pub fn challenge_bytes(challenge: &Challenge) -> [u8; CHALLENGE_LEN] {
    let mut b = [0u8; CHALLENGE_LEN];
    b[..8].copy_from_slice(&CHALLENGE_MAGIC);
    b[8..].copy_from_slice(&challenge.nonce);
    b
}

/// The 40 bytes after the header as a challenge; `None` without the
/// mark (they are samples).
pub fn parse_challenge(b: [u8; CHALLENGE_LEN]) -> Option<Challenge> {
    (b[..8] == CHALLENGE_MAGIC).then(|| {
        let mut nonce = [0u8; 32];
        nonce.copy_from_slice(&b[8..]);
        Challenge { nonce }
    })
}

/// A signature of [`Challenge::message`] as the commands that carry it,
/// in order.
pub fn proof(signature: &[u8; 64]) -> [Command; PROOF_COMMANDS] {
    core::array::from_fn(|k| {
        Command::Proof([
            signature[4 * k],
            signature[4 * k + 1],
            signature[4 * k + 2],
            signature[4 * k + 3],
        ])
    })
}

/// The tuner a server says it has (librtlsdr's `rtlsdr_tuner`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Tuner {
    Unknown = 0,
    E4000 = 1,
    Fc0012 = 2,
    Fc0013 = 3,
    Fc2580 = 4,
    R820T = 5,
    R828D = 6,
}

impl Tuner {
    pub fn from_u32(v: u32) -> Tuner {
        match v {
            1 => Tuner::E4000,
            2 => Tuner::Fc0012,
            3 => Tuner::Fc0013,
            4 => Tuner::Fc2580,
            5 => Tuner::R820T,
            6 => Tuner::R828D,
            _ => Tuner::Unknown,
        }
    }
}

/// What the server sends first: `RTL0`, the tuner type, the number of
/// gain steps ([`Command::SetGainIndex`]'s range), both big-endian.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub tuner: Tuner,
    pub gain_count: u32,
}

impl Header {
    pub const LEN: usize = 12;

    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut b = [0u8; Self::LEN];
        b[..4].copy_from_slice(&MAGIC);
        b[4..8].copy_from_slice(&(self.tuner as u32).to_be_bytes());
        b[8..].copy_from_slice(&self.gain_count.to_be_bytes());
        b
    }

    /// `None` without the magic.
    pub fn parse(b: [u8; Self::LEN]) -> Option<Header> {
        (b[..4] == MAGIC).then(|| Header {
            tuner: Tuner::from_u32(u32::from_be_bytes([b[4], b[5], b[6], b[7]])),
            gain_count: u32::from_be_bytes([b[8], b[9], b[10], b[11]]),
        })
    }
}

/// One client command (`rtl_tcp.c`'s `command_worker`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    /// 0x01: the centre frequency, Hz.
    SetFreq(u32),
    /// 0x02: the sample rate, samples per second.
    SetSampleRate(u32),
    /// 0x03: tuner gain by hand (`true`) or by the tuner's AGC.
    SetGainMode { manual: bool },
    /// 0x04: tuner gain, tenths of a dB.
    SetGain(i32),
    /// 0x05: frequency correction, ppm.
    SetFreqCorrection(i32),
    /// 0x06: one IF stage's gain, tenths of a dB (E4000).
    SetIfGain { stage: u16, tenths_db: i16 },
    /// 0x07: the RTL2832U's counter test mode.
    SetTestMode(bool),
    /// 0x08: the RTL2832U's digital AGC.
    SetAgcMode(bool),
    /// 0x09: direct sampling (0 off, 1 I, 2 Q).
    SetDirectSampling(u32),
    /// 0x0a: offset tuning.
    SetOffsetTuning(bool),
    /// 0x0b: the RTL2832U's crystal, Hz.
    SetRtlXtal(u32),
    /// 0x0c: the tuner's crystal, Hz.
    SetTunerXtal(u32),
    /// 0x0d: tuner gain by index into the tuner's table.
    SetGainIndex(u32),
    /// 0x0e: antenna-port power.
    SetBiasTee(bool),
    /// 0xed, not `rtl_tcp`'s: the next four bytes of the signature that
    /// answers a [`Challenge`] ([`proof`]).
    Proof([u8; 4]),
    /// An opcode `rtl_tcp` does not have.
    Unknown { opcode: u8, param: u32 },
}

impl Command {
    pub const LEN: usize = 5;

    pub fn parse(b: [u8; Self::LEN]) -> Command {
        let p = u32::from_be_bytes([b[1], b[2], b[3], b[4]]);
        match b[0] {
            0x01 => Command::SetFreq(p),
            0x02 => Command::SetSampleRate(p),
            0x03 => Command::SetGainMode { manual: p != 0 },
            0x04 => Command::SetGain(p as i32),
            0x05 => Command::SetFreqCorrection(p as i32),
            0x06 => Command::SetIfGain {
                stage: (p >> 16) as u16,
                tenths_db: p as u16 as i16,
            },
            0x07 => Command::SetTestMode(p != 0),
            0x08 => Command::SetAgcMode(p != 0),
            0x09 => Command::SetDirectSampling(p),
            0x0a => Command::SetOffsetTuning(p != 0),
            0x0b => Command::SetRtlXtal(p),
            0x0c => Command::SetTunerXtal(p),
            0x0d => Command::SetGainIndex(p),
            0x0e => Command::SetBiasTee(p != 0),
            0xed => Command::Proof(p.to_be_bytes()),
            opcode => Command::Unknown { opcode, param: p },
        }
    }

    pub fn opcode(&self) -> u8 {
        match *self {
            Command::SetFreq(_) => 0x01,
            Command::SetSampleRate(_) => 0x02,
            Command::SetGainMode { .. } => 0x03,
            Command::SetGain(_) => 0x04,
            Command::SetFreqCorrection(_) => 0x05,
            Command::SetIfGain { .. } => 0x06,
            Command::SetTestMode(_) => 0x07,
            Command::SetAgcMode(_) => 0x08,
            Command::SetDirectSampling(_) => 0x09,
            Command::SetOffsetTuning(_) => 0x0a,
            Command::SetRtlXtal(_) => 0x0b,
            Command::SetTunerXtal(_) => 0x0c,
            Command::SetGainIndex(_) => 0x0d,
            Command::SetBiasTee(_) => 0x0e,
            Command::Proof(_) => 0xed,
            Command::Unknown { opcode, .. } => opcode,
        }
    }

    fn param(&self) -> u32 {
        match *self {
            Command::SetFreq(p)
            | Command::SetSampleRate(p)
            | Command::SetDirectSampling(p)
            | Command::SetRtlXtal(p)
            | Command::SetTunerXtal(p)
            | Command::SetGainIndex(p)
            | Command::Unknown { param: p, .. } => p,
            Command::SetGain(p) | Command::SetFreqCorrection(p) => p as u32,
            Command::Proof(bytes) => u32::from_be_bytes(bytes),
            Command::SetGainMode { manual: on }
            | Command::SetTestMode(on)
            | Command::SetAgcMode(on)
            | Command::SetOffsetTuning(on)
            | Command::SetBiasTee(on) => on as u32,
            Command::SetIfGain { stage, tenths_db } => {
                (stage as u32) << 16 | tenths_db as u16 as u32
            }
        }
    }

    /// The command as a client sends it.
    pub fn to_bytes(&self) -> [u8; Self::LEN] {
        let p = self.param().to_be_bytes();
        [self.opcode(), p[0], p[1], p[2], p[3]]
    }

    /// What the command sets: a later command with the same slot makes an
    /// earlier one moot.
    #[cfg(feature = "std")]
    pub(crate) fn slot(&self) -> (u8, u16) {
        match *self {
            Command::SetIfGain { stage, .. } => (0x06, stage),
            _ => (self.opcode(), 0),
        }
    }
}

/// One command to the radio. An `Err` is a refusal — a setting
/// the radio lacks or a value it will not take — and leaves the radio as
/// it was; a radio that is gone shows at the next [`Radio::read`].
pub fn apply<R: Radio + ?Sized>(radio: &mut R, command: Command) -> Result<()> {
    match command {
        Command::SetFreq(hz) => radio.set_freq(tunable(radio, hz as f64)?),
        Command::SetSampleRate(sps) => radio.set_rate(positive("sample rate", sps as f64)?),
        Command::SetGainMode { manual } => off_is_done(!manual, radio.set_auto_gain(!manual)),
        Command::SetGain(tenths_db) => radio.set_tuner_gain(tenths_db as f64 / 10.0),
        Command::SetFreqCorrection(ppm) => radio.set_ppm(ppm as f64),
        Command::SetAgcMode(on) => off_is_done(on, radio.set_agc(on)),
        Command::SetGainIndex(i) => {
            let gains = radio.gains_db();
            match gains.get(i as usize) {
                Some(&db) => radio.set_tuner_gain(db),
                None => Err(unsupported(format!(
                    "gain index {i} (there are {})",
                    gains.len()
                ))),
            }
        }
        Command::SetBiasTee(on) => radio.set_bias_tee(on),
        Command::SetIfGain { .. } => Err(unsupported("IF stage gain (an E4000's)")),
        // None of these is ever on: a client that turns one off (Gqrx
        // does, on connecting) has what it asked for.
        Command::SetTestMode(false)
        | Command::SetDirectSampling(0)
        | Command::SetOffsetTuning(false) => Ok(()),
        Command::SetTestMode(true) => Err(unsupported("test mode")),
        Command::SetDirectSampling(_) => Err(unsupported("direct sampling")),
        Command::SetOffsetTuning(true) => Err(unsupported("offset tuning")),
        Command::SetRtlXtal(_) | Command::SetTunerXtal(_) => {
            Err(unsupported("crystal frequency (use the ppm correction)"))
        }
        Command::Proof(_) => Err(unsupported(
            "a signature (the server takes these, not the radio)",
        )),
        Command::Unknown { opcode, .. } => Err(unsupported(format!("opcode {opcode:#04x}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn the_header_is_rtl0_then_two_big_endian_words() {
        let h = Header {
            tuner: Tuner::R820T,
            gain_count: 29,
        };
        assert_eq!(h.to_bytes(), *b"RTL0\0\0\0\x05\0\0\0\x1d");
        assert_eq!(Header::parse(h.to_bytes()), Some(h));
        assert_eq!(Header::parse(*b"RTL1\0\0\0\x05\0\0\0\x1d"), None);
    }

    #[test]
    fn commands_parse_as_rtl_tcp_sends_them() {
        // 100 MHz = 0x05F5E100.
        assert_eq!(
            Command::parse([0x01, 0x05, 0xF5, 0xE1, 0x00]),
            Command::SetFreq(100_000_000)
        );
        assert_eq!(
            Command::parse([0x04, 0, 0, 0x01, 0xF0]),
            Command::SetGain(496)
        );
        assert_eq!(
            Command::parse([0x05, 0xFF, 0xFF, 0xFF, 0xFE]),
            Command::SetFreqCorrection(-2)
        );
        assert_eq!(
            Command::parse([0x06, 0, 3, 0xFF, 0xE2]),
            Command::SetIfGain {
                stage: 3,
                tenths_db: -30
            }
        );
        assert_eq!(
            Command::parse([0x03, 0, 0, 0, 1]),
            Command::SetGainMode { manual: true }
        );
        assert_eq!(
            Command::parse([0x7f, 0, 0, 0, 9]),
            Command::Unknown {
                opcode: 0x7f,
                param: 9
            }
        );
    }

    #[test]
    fn a_challenge_is_marked_and_its_proof_is_the_signature_in_order() {
        let c = Challenge { nonce: [7; 32] };
        assert_eq!(parse_challenge(challenge_bytes(&c)), Some(c));
        assert_eq!(parse_challenge([128; CHALLENGE_LEN]), None);

        let signature: [u8; 64] = core::array::from_fn(|k| k as u8);
        let wire: Vec<u8> = proof(&signature)
            .iter()
            .flat_map(|c| c.to_bytes())
            .collect();
        assert_eq!(wire.len(), 80);
        for (k, command) in wire.chunks(5).enumerate() {
            assert_eq!(command[0], 0xed);
            assert_eq!(command[1..], signature[4 * k..4 * k + 4]);
        }
    }

    /// A radio with nothing optional: every setting it lacks is refused
    /// when turned on, and done when turned off.
    #[test]
    fn turning_off_what_a_radio_lacks_is_done() {
        use crate::radio::{Iq, State, Stopped};
        struct Plain;
        impl Radio for Plain {
            fn label(&self) -> alloc::string::String {
                "plain".into()
            }
            fn state(&self) -> State {
                State::default()
            }
            fn set_freq(&mut self, _: f64) -> Result<()> {
                Ok(())
            }
            fn set_rate(&mut self, _: f64) -> Result<()> {
                Ok(())
            }
            fn set_gain(&mut self, _: f64) -> Result<()> {
                Ok(())
            }
            fn read(&mut self, _: &mut [Iq]) -> Result<usize> {
                Ok(0)
            }
            fn stop(&mut self) -> Result<Stopped> {
                Ok(Stopped::default())
            }
        }
        let off = [
            Command::SetGainMode { manual: true },
            Command::SetAgcMode(false),
            Command::SetTestMode(false),
            Command::SetDirectSampling(0),
            Command::SetOffsetTuning(false),
        ];
        let on = [
            Command::SetGainMode { manual: false },
            Command::SetAgcMode(true),
            Command::SetTestMode(true),
            Command::SetDirectSampling(1),
            Command::SetOffsetTuning(true),
            // Power on a port is not assumed either way.
            Command::SetBiasTee(true),
            Command::SetBiasTee(false),
        ];
        for command in off {
            assert!(apply(&mut Plain, command).is_ok(), "{command:?}");
        }
        for command in on {
            assert!(apply(&mut Plain, command).is_err(), "{command:?}");
        }
        use crate::sdr::{self, Ask};
        assert!(sdr::apply(&mut Plain, &Ask::AutoGain(false)).is_ok());
        assert!(sdr::apply(&mut Plain, &Ask::Agc(false)).is_ok());
        assert!(sdr::apply(&mut Plain, &Ask::AutoGain(true)).is_err());
        assert!(sdr::apply(&mut Plain, &Ask::BiasTee(false)).is_err());
    }

    #[test]
    fn every_command_survives_its_bytes() {
        for op in (0u8..=0x10).chain([0xed]) {
            for p in [0u32, 1, 0x0003_FFE2, 100_000_000, u32::MAX] {
                let b = [
                    op,
                    (p >> 24) as u8,
                    (p >> 16) as u8,
                    (p >> 8) as u8,
                    p as u8,
                ];
                let c = Command::parse(b);
                assert_eq!(Command::parse(c.to_bytes()), c, "{b:02x?}");
                assert_eq!(c.opcode(), op);
            }
        }
    }
}
