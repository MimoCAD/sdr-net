//! What the server needs of a radio.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

pub use sdr_core::Iq;
pub use sdr_core::gain::Stage;

use crate::rtl::{R820T_GAINS_DB, Tuner};
use crate::{Error, Result};

/// What a radio counted between its first [`Radio::read`] and
/// [`Radio::stop`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stopped {
    /// Samples the radio handed out.
    pub samples: u64,
    /// Samples the radio lost before they reached the host, as it counts
    /// them (on some radios a floor).
    pub lost: u64,
}

impl core::ops::AddAssign for Stopped {
    fn add_assign(&mut self, more: Stopped) {
        self.samples += more.samples;
        self.lost += more.lost;
    }
}

/// Which family of radio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Other = 0,
    /// An RTL2832U dongle.
    RtlSdr = 1,
    /// A HackRF (One, Pro); the label says which.
    HackRf = 2,
    /// An Ettus USRP.
    Usrp = 3,
}

impl Kind {
    pub fn from_u8(v: u8) -> Kind {
        match v {
            1 => Kind::RtlSdr,
            2 => Kind::HackRf,
            3 => Kind::Usrp,
            _ => Kind::Other,
        }
    }
}

/// One gain stage of a radio: which, and the dB of each level it can be
/// set to, lowest first.
#[derive(Clone, Debug, PartialEq)]
pub struct StageInfo {
    pub stage: Stage,
    pub levels_db: Vec<f64>,
}

/// What a radio is and can do: what an `SDR0` client is told first.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    pub kind: Kind,
    /// The radio, for a person (product and serial).
    pub label: String,
    /// Bits per I or Q at its converter.
    pub native_bits: u8,
    /// The tunable range, Hz.
    pub freq_range_hz: (f64, f64),
    /// The sample rates it delivers, samples per second.
    pub rate_range_sps: (f64, f64),
    /// Its gain stages, in signal order.
    pub stages: Vec<StageInfo>,
}

/// How a radio is set now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// The frequency the samples are centred on, Hz.
    pub freq_hz: f64,
    /// Samples per second.
    pub rate_sps: f64,
    /// Overall gain, dB, as the radio counts it.
    pub gain_db: f64,
    /// Each stage's level (an index into its [`StageInfo::levels_db`]).
    pub levels: Vec<(Stage, u16)>,
}

/// A receiver a client can drive. The server calls everything from one
/// thread.
///
/// The settings a radio may not have default to an [`Error::Unsupported`]
/// refusal; the server reports a refused command and carries on.
pub trait Radio {
    /// The radio, for a person (product and serial).
    fn label(&self) -> String;

    /// What the radio is and can do. Unless said: any frequency, any
    /// rate, 8 bits, no stages.
    fn info(&self) -> Info {
        Info {
            kind: Kind::Other,
            label: self.label(),
            native_bits: 8,
            freq_range_hz: (0.0, f64::INFINITY),
            rate_range_sps: (0.0, f64::INFINITY),
            stages: Vec::new(),
        }
    }

    /// How the radio is set now.
    fn state(&self) -> State;

    /// The tuner an `rtl_tcp` header names. Clients choose their gain
    /// table by it, so a radio that is no RTL-SDR does best saying R820T.
    fn tuner(&self) -> Tuner {
        Tuner::R820T
    }

    /// The gain steps an `rtl_tcp` client sees, dB, lowest first: the
    /// header carries their count and `SetGainIndex` picks one for
    /// [`Radio::set_tuner_gain`].
    fn gains_db(&self) -> Vec<f64> {
        R820T_GAINS_DB.to_vec()
    }

    /// The centre frequency, Hz.
    fn set_freq(&mut self, hz: f64) -> Result<()>;

    /// The sample rate, samples per second. Refused, the rate stays.
    fn set_rate(&mut self, sps: f64) -> Result<()>;

    /// Overall gain, dB, as the radio counts it ([`State::gain_db`]).
    fn set_gain(&mut self, db: f64) -> Result<()>;

    /// Gain as an `rtl_tcp` client means it: on the scale of
    /// [`Radio::gains_db`]. The radio's own scale unless it differs.
    fn set_tuner_gain(&mut self, db: f64) -> Result<()> {
        self.set_gain(db)
    }

    /// One stage to one of its levels ([`Info::stages`]).
    fn set_stage_level(&mut self, stage: Stage, level: u16) -> Result<()> {
        let _ = level;
        Err(unsupported(format!("a {} gain stage", stage.key())))
    }

    /// The analog filter's bandwidth, Hz.
    fn set_bandwidth(&mut self, hz: f64) -> Result<()> {
        let _ = hz;
        Err(unsupported("a bandwidth setting"))
    }

    /// The tuner's own gain control, on or off.
    fn set_auto_gain(&mut self, on: bool) -> Result<()> {
        let _ = on;
        Err(unsupported("automatic gain"))
    }

    /// The digital AGC after the converter, on or off.
    fn set_agc(&mut self, on: bool) -> Result<()> {
        let _ = on;
        Err(unsupported("digital AGC"))
    }

    /// The reference's error, ppm (positive: it runs fast).
    fn set_ppm(&mut self, ppm: f64) -> Result<()> {
        let _ = ppm;
        Err(unsupported("frequency correction"))
    }

    /// Antenna-port power, on or off.
    fn set_bias_tee(&mut self, on: bool) -> Result<()> {
        let _ = on;
        Err(unsupported("bias tee"))
    }

    /// Samples into `buf`, full scale ±32768 whatever the converter's
    /// width (a narrower one's samples shifted up, as the sdr-* drivers
    /// hand them out). Returns how many; 0 when none came within a
    /// fraction of a second (the server looks for commands between
    /// reads). Starts the radio receiving if it is not. An error ends
    /// the server: the radio is taken to be gone.
    fn read(&mut self, buf: &mut [Iq]) -> Result<usize>;

    /// Stop receiving (nobody is listening); settings stay.
    fn stop(&mut self) -> Result<Stopped>;
}

/// Turning off what a radio does not have is done, not refused: a
/// client that says "manual gain" to a radio with no AGC has what it
/// asked for.
pub(crate) fn off_is_done(on: bool, done: Result<()>) -> Result<()> {
    match done {
        Err(Error::Unsupported { .. }) if !on => Ok(()),
        other => other,
    }
}

/// A value a client asked for, if it is a number at all: no radio is
/// handed a NaN or an infinity.
pub(crate) fn finite(what: &str, value: f64) -> Result<f64> {
    match value.is_finite() {
        true => Ok(value),
        false => Err(unsupported(format!("a {what} of {value}"))),
    }
}

/// A rate or a width a client asked for: a number, and more than nothing.
pub(crate) fn positive(what: &str, value: f64) -> Result<f64> {
    match finite(what, value)? > 0.0 {
        true => Ok(value),
        false => Err(unsupported(format!("a {what} of {value}"))),
    }
}

/// A frequency a client asked for, if the radio says it tunes there.
pub(crate) fn tunable<R: Radio + ?Sized>(radio: &R, hz: f64) -> Result<f64> {
    let (low, high) = radio.info().freq_range_hz;
    match finite("frequency", hz)? >= low && hz <= high {
        true => Ok(hz),
        false => Err(unsupported(format!(
            "{hz} Hz (the radio tunes {low} to {high} Hz)"
        ))),
    }
}

pub(crate) fn unsupported(what: impl Into<String>) -> Error {
    Error::Unsupported {
        backend: "sdr-net",
        what: what.into(),
    }
}
