//! The [`Radio`] over `sdr-driver`: whichever of an RTL-SDR, a HackRF and
//! a USRP B2xx the build has.

use std::format;
use std::string::String;
use std::time::{Duration, Instant};
use std::vec::Vec;

use sdr_core::block_on;
use sdr_driver::{
    Backend, Device, Iq, Loss, Stage, Stream, StreamConfig, StreamReport, TuneRequest,
};

use crate::radio::{Info, Kind, Radio, StageInfo, State as Settings, Stopped, unsupported};
use crate::rtl::R820T_GAINS_DB;
use crate::{Error, Result};

/// How long one receive waits before [`Radio::read`] returns empty.
const RECV_TIMEOUT_SECS: f64 = 0.25;

/// How long [`Radio::read`] keeps filling a buffer a radio fills in small
/// pieces (a USRP's packets).
const FILL_LIMIT: Duration = Duration::from_millis(20);

/// The largest correction [`Radio::set_ppm`] takes (sdr-rtl's limit).
const PPM_LIMIT: f64 = 1000.0;

/// The VGA code librtlsdr holds while the gain is set by hand (its
/// "16.3 dB"); sdr-rtl opens at it too.
#[cfg(feature = "rtl")]
const RTL_VGA_CODE: usize = 8;

/// The R820T's LNA and mixer codes for a gain, as librtlsdr picks them:
/// it steps the LNA, then the mixer, in turn until its table reaches the
/// gain, so step k of [`R820T_GAINS_DB`] is LNA ⌈k/2⌉ and mixer ⌊k/2⌋ —
/// but for the last, which skips a rung (LNA 15, mixer 14).
#[cfg(feature = "rtl")]
fn rtl_codes(db: f64) -> (usize, usize) {
    let last = R820T_GAINS_DB.len() - 1;
    match R820T_GAINS_DB.iter().position(|&g| g + 0.05 >= db) {
        Some(k) if k < last => (k.div_ceil(2), k / 2),
        _ => (15, 14),
    }
}

enum State {
    Idle(Device),
    Streaming(Stream),
    /// A stream failed to finish and took the radio with it.
    Lost,
}

/// An `sdr-driver` radio as the server drives it: idle between clients,
/// a stream while one listens. A rate change ends the stream and starts
/// another (no driver changes the rate of a running one).
///
/// What each radio does with what clients ask:
///
/// | | RTL-SDR | HackRF | USRP |
/// |---|---|---|---|
/// | gain, dB (`SDR0`) | the driver's: LNA, mixer, VGA, 0–109 | the driver's: LNA, VGA, 0–102 | the driver's, 0–76 |
/// | gain, dB (`rtl_tcp`) | librtlsdr's: its R820T table's LNA and mixer codes, the VGA fixed | the driver's | the driver's |
/// | gain steps (`rtl_tcp`) | librtlsdr's R820T table | 29 even steps over the range | 29 even steps over the range |
/// | stage levels (`SDR0`) | LNA, mixer, VGA | amp, LNA, VGA | PGA |
/// | tuner AGC, digital AGC | the tuner's, the demodulator's IF loop | refused | refused |
/// | ppm | the driver's correction | the tuning scaled | the tuning scaled |
/// | bias tee | as sdr-rtl answers | antenna-port power | refused |
///
/// Samples are the drivers' own: sc16, an 8-bit radio's in the top byte.
pub struct DriverRadio {
    state: State,
    backend: Backend,
    label: String,
    gains: Vec<f64>,
    config: StreamConfig,
    /// The most samples one receive hands out.
    max_samps: usize,
    /// What the radio is, kept for while a stream holds it.
    info: Info,
    /// The frequency last asked for, Hz; 0 before any.
    freq_hz: f64,
    /// The rate last set, samples per second; 0 before any.
    rate_sps: f64,
    /// The correction applied to the tuning here, for a radio whose
    /// driver has none.
    tune_ppm: f64,
    counted: Stopped,
}

impl DriverRadio {
    /// Open a radio by `sdr-driver`'s spec: `""` (the first found),
    /// `rtl:`, `rtl:serial=…`, `hackrf:`, `uhd:type=b200`.
    pub fn open(spec: &str) -> Result<DriverRadio> {
        sdr_driver::blocking::Device::open(spec).map(|d| DriverRadio::new(d.into_async()))
    }

    /// An open radio, as it is set.
    pub fn new(device: Device) -> DriverRadio {
        let backend = device.caps().backend;
        let info = describe(&device);
        DriverRadio {
            backend,
            label: device.label(),
            gains: gain_steps(&device),
            freq_hz: device.freq().unwrap_or(0.0),
            rate_sps: device.rate().unwrap_or(0.0),
            state: State::Idle(device),
            config: StreamConfig::default(),
            max_samps: 1,
            info,
            tune_ppm: 0.0,
            counted: Stopped::default(),
        }
    }

    /// How each client's stream is made (the drivers' defaults unless
    /// set).
    pub fn with_stream_config(mut self, config: StreamConfig) -> DriverRadio {
        self.config = config;
        self
    }

    /// Which driver the radio is.
    pub fn backend(&self) -> Backend {
        self.backend
    }

    fn check(&self) -> Result<()> {
        match self.state {
            State::Lost => Err(Error::Device {
                backend: "sdr-net",
                context: "radio",
                message: "lost when its stream failed to finish".into(),
            }),
            _ => Ok(()),
        }
    }

    /// End the stream, if one runs, and count what it reports.
    fn finish(&mut self) -> Result<()> {
        match core::mem::replace(&mut self.state, State::Lost) {
            State::Streaming(s) => {
                let done = block_on(s.finish())?;
                self.count(&done.report);
                self.state = State::Idle(done.device);
            }
            other => self.state = other,
        }
        self.check()
    }

    fn count(&mut self, report: &StreamReport) {
        self.counted.samples += report.samples;
        self.counted.lost += match report.lost {
            Loss::None => 0,
            Loss::Exact(n) | Loss::AtLeast(n) => n,
        };
    }

    /// Start a stream, if none runs. A radio that will not stream is
    /// handed back idle.
    fn start(&mut self) -> Result<()> {
        match core::mem::replace(&mut self.state, State::Lost) {
            State::Idle(d) => match block_on(d.into_stream(&self.config)) {
                Ok(s) => {
                    self.max_samps = s.max_num_samps().max(1);
                    self.state = State::Streaming(s);
                }
                Err(e) => {
                    self.state = State::Idle(*e.device);
                    return Err(e.error);
                }
            },
            other => self.state = other,
        }
        self.check()
    }

    /// Tune to the frequency asked for, under the correction kept here.
    fn tune(&mut self) -> Result<()> {
        let req = TuneRequest::auto(self.freq_hz / (1.0 + self.tune_ppm * 1e-6));
        match &mut self.state {
            State::Idle(d) => block_on(d.set_freq(&req)).map(drop),
            State::Streaming(s) => block_on(s.retune(&req)).map(drop),
            State::Lost => self.check(),
        }
    }

    /// Run `f` on the RTL-SDR underneath, idle or inside a stream's
    /// pause; `None` when the radio is not one.
    #[cfg(feature = "rtl")]
    fn on_rtl<T>(
        &mut self,
        f: impl AsyncFnOnce(&mut sdr_driver::rtl::Rtl) -> Result<T>,
    ) -> Option<Result<T>> {
        match &mut self.state {
            State::Idle(d) => d.as_rtl().map(|r| block_on(f(r))),
            State::Streaming(s) => s
                .as_rtl()
                .map(|s| block_on(s.reconfigure(f)).map(|(t, _)| t)),
            State::Lost => None,
        }
    }

    /// Run `f` on the HackRF underneath, idle or while it streams; `None`
    /// when the radio is not one.
    #[cfg(feature = "hackrf")]
    fn on_hackrf<T>(
        &mut self,
        f: impl AsyncFnOnce(&mut sdr_driver::hackrf::HackRf) -> Result<T>,
    ) -> Option<Result<T>> {
        match &mut self.state {
            State::Idle(d) => d.as_hackrf().map(|h| block_on(f(h))),
            State::Streaming(s) => s
                .as_hackrf()
                .map(|s| block_on(s.reconfigure(f)).map(|(t, _)| t)),
            State::Lost => None,
        }
    }
}

impl From<Device> for DriverRadio {
    fn from(device: Device) -> DriverRadio {
        DriverRadio::new(device)
    }
}

/// What a radio is and can do, as the driver says.
fn describe(device: &Device) -> Info {
    let caps = device.caps();
    Info {
        kind: match caps.backend {
            Backend::Rtl => Kind::RtlSdr,
            Backend::HackRf => Kind::HackRf,
            Backend::Usrp => Kind::Usrp,
        },
        label: device.label(),
        native_bits: caps.native_bits,
        freq_range_hz: caps.freq_range,
        rate_range_sps: caps.rate_range,
        stages: device
            .stages()
            .into_iter()
            .filter_map(|stage| {
                let levels_db = device.stage_levels_db(stage)?;
                Some(StageInfo { stage, levels_db })
            })
            .collect(),
    }
}

/// The steps `SetGainIndex` picks from. An RTL-SDR's are librtlsdr's
/// R820T table, which clients show by name; any other radio's are as many
/// even steps over the range its overall gain is spread across (every
/// stage but a switched amplifier, which the drivers' `set_gain` leaves
/// alone).
fn gain_steps(device: &Device) -> Vec<f64> {
    if device.caps().backend == Backend::Rtl {
        return R820T_GAINS_DB.to_vec();
    }
    let max: f64 = device
        .stages()
        .into_iter()
        .filter(|&s| s != Stage::Amp)
        .filter_map(|s| device.stage_levels_db(s))
        .map(|levels| levels.into_iter().fold(0.0, f64::max))
        .sum();
    let last = (R820T_GAINS_DB.len() - 1) as f64;
    (0..R820T_GAINS_DB.len())
        .map(|i| max * i as f64 / last)
        .collect()
}

impl Radio for DriverRadio {
    fn label(&self) -> String {
        self.label.clone()
    }

    fn gains_db(&self) -> Vec<f64> {
        self.gains.clone()
    }

    fn set_freq(&mut self, hz: f64) -> Result<()> {
        self.check()?;
        let before = core::mem::replace(&mut self.freq_hz, hz);
        self.tune().inspect_err(|_| self.freq_hz = before)
    }

    fn set_rate(&mut self, sps: f64) -> Result<()> {
        self.check()?;
        if sps == self.rate_sps {
            return Ok(());
        }
        self.finish()?;
        if let State::Idle(d) = &mut self.state {
            block_on(d.set_rate(sps))?;
            self.rate_sps = sps;
        }
        Ok(())
    }

    fn info(&self) -> Info {
        self.info.clone()
    }

    fn state(&self) -> Settings {
        let levels = |readings: Vec<sdr_driver::StageReading>| {
            readings
                .into_iter()
                .map(|r| (r.stage, r.level as u16))
                .collect()
        };
        match &self.state {
            State::Idle(d) => Settings {
                freq_hz: d.freq().unwrap_or(self.freq_hz),
                rate_sps: d.rate().unwrap_or(self.rate_sps),
                gain_db: d.gain().unwrap_or(0.0),
                levels: levels(d.stage_readings().unwrap_or_default()),
            },
            State::Streaming(s) => Settings {
                freq_hz: s.freq().unwrap_or(self.freq_hz),
                rate_sps: s.rate(),
                gain_db: s.gain(),
                levels: levels(s.stage_readings()),
            },
            State::Lost => Settings::default(),
        }
    }

    fn set_gain(&mut self, db: f64) -> Result<()> {
        match &mut self.state {
            State::Idle(d) => block_on(d.set_gain(db)),
            State::Streaming(s) => block_on(s.set_gain(db)).map(drop),
            State::Lost => self.check(),
        }
    }

    fn set_tuner_gain(&mut self, db: f64) -> Result<()> {
        self.check()?;
        // An RTL-SDR's gain is rtl_tcp's own scale, and sdr-rtl's is
        // another (dB above every stage's lowest, the VGA's included):
        // the codes librtlsdr would write, in one pause.
        #[cfg(feature = "rtl")]
        if let Some(done) = self.on_rtl(async |rtl| {
            use sdr_driver::rtl::Stage;
            let (lna, mixer) = rtl_codes(db);
            rtl.set_stage_level(Stage::Lna, lna).await?;
            rtl.set_stage_level(Stage::Mixer, mixer).await?;
            rtl.set_stage_level(Stage::Vga, RTL_VGA_CODE).await
        }) {
            return done;
        }
        self.set_gain(db)
    }

    fn set_stage_level(&mut self, stage: Stage, level: u16) -> Result<()> {
        match &mut self.state {
            State::Idle(d) => block_on(d.set_stage_level(stage, level as usize)),
            State::Streaming(s) => block_on(s.set_stage_level(stage, level as usize)).map(drop),
            State::Lost => self.check(),
        }
    }

    fn set_bandwidth(&mut self, hz: f64) -> Result<()> {
        match &mut self.state {
            State::Idle(d) => block_on(d.set_bandwidth(hz)),
            State::Streaming(s) => block_on(s.set_bandwidth(hz)).map(drop),
            State::Lost => self.check(),
        }
    }

    fn set_auto_gain(&mut self, on: bool) -> Result<()> {
        self.check()?;
        #[cfg(feature = "rtl")]
        if let Some(done) = self.on_rtl(async |rtl| {
            let demod = rtl.demod_agc();
            rtl.set_agc(on, demod).await
        }) {
            return done;
        }
        let _ = on;
        Err(unsupported("automatic gain (this radio has no AGC)"))
    }

    fn set_agc(&mut self, on: bool) -> Result<()> {
        self.check()?;
        #[cfg(feature = "rtl")]
        if let Some(done) = self.on_rtl(async |rtl| {
            let tuner = rtl.tuner_agc();
            rtl.set_agc(tuner, on).await
        }) {
            return done;
        }
        let _ = on;
        Err(unsupported("digital AGC (this radio has none)"))
    }

    fn set_ppm(&mut self, ppm: f64) -> Result<()> {
        self.check()?;
        if !ppm.is_finite() || ppm.abs() > PPM_LIMIT {
            return Err(unsupported(format!(
                "a correction of {ppm} ppm (at most ±{PPM_LIMIT})"
            )));
        }
        #[cfg(feature = "rtl")]
        if let Some(done) = self.on_rtl(async |rtl| rtl.set_ppm(ppm).await) {
            return done;
        }
        // No correction in the driver: the reference runs fast by `ppm`,
        // so the radio is asked for that much less. The sample rate keeps
        // the reference's error.
        let before = core::mem::replace(&mut self.tune_ppm, ppm);
        if self.freq_hz > 0.0 {
            self.tune().inspect_err(|_| self.tune_ppm = before)?;
        }
        Ok(())
    }

    fn set_bias_tee(&mut self, on: bool) -> Result<()> {
        self.check()?;
        #[cfg(feature = "rtl")]
        if let Some(done) = self.on_rtl(async |rtl| rtl.set_bias_tee(on)) {
            return done;
        }
        #[cfg(feature = "hackrf")]
        if let Some(done) = self.on_hackrf(async |h| h.set_bias_tee(on).await) {
            return done;
        }
        // A radio with no bias tee has it off.
        if !on {
            return Ok(());
        }
        Err(unsupported("bias tee (this radio has none)"))
    }

    fn read(&mut self, buf: &mut [Iq]) -> Result<usize> {
        self.start()?;
        let State::Streaming(stream) = &mut self.state else {
            unreachable!("start leaves a stream or an error");
        };
        let began = Instant::now();
        let mut n = 0;
        while n < buf.len() {
            let want = (buf.len() - n).min(self.max_samps);
            let info = block_on(stream.recv_into(&mut buf[n..n + want], RECV_TIMEOUT_SECS))?;
            n += info.n_samples;
            // Again only while a whole receive still fits and the radio
            // is handing out pieces promptly.
            if info.n_samples == 0
                || buf.len() - n < self.max_samps
                || began.elapsed() >= FILL_LIMIT
            {
                break;
            }
        }
        Ok(n)
    }

    fn stop(&mut self) -> Result<Stopped> {
        self.finish()?;
        Ok(core::mem::take(&mut self.counted))
    }
}

#[cfg(all(test, feature = "rtl"))]
mod tests {
    use super::*;

    /// librtlsdr's walk over its own step tables (tenths of a dB,
    /// `tuner_r82xx.c`) lands on its gain table at the codes
    /// [`rtl_codes`] gives.
    #[test]
    fn an_rtl_gain_is_the_codes_librtlsdr_writes() {
        const LNA: [i32; 16] = [0, 9, 13, 40, 38, 13, 31, 22, 26, 31, 26, 14, 19, 5, 35, 13];
        const MIXER: [i32; 16] = [0, 5, 10, 10, 19, 9, 10, 25, 17, 10, 8, 16, 13, 6, 3, -8];
        for (k, &db) in R820T_GAINS_DB.iter().enumerate() {
            let (lna, mixer) = rtl_codes(db);
            let tenths: i32 = LNA[..=lna].iter().chain(&MIXER[..=mixer]).sum();
            assert_eq!(tenths, (db * 10.0).round() as i32, "step {k}");
            // The walk itself, for the gain asked.
            let (mut l, mut m, mut total) = (0, 0, 0);
            for _ in 0..15 {
                if total >= tenths {
                    break;
                }
                l += 1;
                total += LNA[l];
                if total >= tenths {
                    break;
                }
                m += 1;
                total += MIXER[m];
            }
            assert_eq!((l, m), (lna, mixer), "step {k}");
        }
        // Between steps the next one up; past the table its top.
        assert_eq!(rtl_codes(20.0), rtl_codes(20.7));
        assert_eq!(rtl_codes(-5.0), (0, 0));
        assert_eq!(rtl_codes(99.0), (15, 14));
    }
}
