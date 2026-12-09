//! Bass and treble tone controls, applied to the PCM every output plays.
//!
//! The player gives every reader it hands to an engine an [`Equaliser`]
//! sharing one [`EqControl`], so a change is heard in the song already
//! playing. Bass is a low shelf at [`BASS_HZ`], treble a high shelf at
//! [`TREBLE_HZ`] (Audio EQ Cookbook biquads, slope 1). A boost first lowers
//! the whole signal by the largest boost, so the boosted band comes back to
//! its old level instead of clipping; samples that still go over full scale
//! saturate. While both controls are at 0 the bytes pass through untouched.

use std::f64::consts::PI;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::db::Db;
use crate::source::PcmReader;

/// Settings key holding the bass level in whole dB.
pub const BASS_SETTING: &str = "eq_bass";
/// Settings key holding the treble level in whole dB.
pub const TREBLE_SETTING: &str = "eq_treble";
/// The largest boost or cut, in dB.
pub const MAX_DB: i8 = 6;
/// The bass shelf's corner frequency (half its gain).
pub const BASS_HZ: f64 = 150.0;
/// The treble shelf's corner frequency (half its gain).
pub const TREBLE_HZ: f64 = 6_000.0;

const SAMPLE_RATE: f64 = 48_000.0;
/// s16le stereo: one frame is two 2-byte samples.
const BYTES_PER_FRAME: usize = 4;

/// The tone controls, in whole dB from -[`MAX_DB`] to +[`MAX_DB`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EqSettings {
    pub bass: i8,
    pub treble: i8,
}

impl EqSettings {
    pub fn is_flat(self) -> bool {
        self.bass == 0 && self.treble == 0
    }

    /// Whether both levels are within ±[`MAX_DB`].
    pub fn is_valid(self) -> bool {
        (-MAX_DB..=MAX_DB).contains(&self.bass) && (-MAX_DB..=MAX_DB).contains(&self.treble)
    }
}

/// The stored levels: 0 when missing or invalid, else clamped to ±[`MAX_DB`].
pub fn eq_settings(db: &Db) -> anyhow::Result<EqSettings> {
    let level = |key: &str| -> anyhow::Result<i8> {
        Ok(db
            .setting(key)?
            .and_then(|v| v.trim().parse::<i64>().ok())
            .map_or(0, |v: i64| {
                v.clamp(-i64::from(MAX_DB), i64::from(MAX_DB)) as i8
            }))
    };
    Ok(EqSettings {
        bass: level(BASS_SETTING)?,
        treble: level(TREBLE_SETTING)?,
    })
}

pub fn set_eq_settings(db: &Db, settings: EqSettings) -> anyhow::Result<()> {
    db.set_setting(BASS_SETTING, &settings.bass.to_string())?;
    db.set_setting(TREBLE_SETTING, &settings.treble.to_string())
}

/// The levels the player has set, shared with every [`Equaliser`] reader.
#[derive(Clone, Debug, Default)]
pub struct EqControl(Arc<Mutex<EqSettings>>);

impl EqControl {
    pub fn get(&self) -> EqSettings {
        *self.0.lock().unwrap()
    }

    pub fn set(&self, settings: EqSettings) {
        *self.0.lock().unwrap() = settings;
    }
}

/// One biquad's coefficients, normalised so that a0 = 1.
#[derive(Clone, Copy, Debug)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl Biquad {
    /// A low shelf (`high` false) or high shelf (`high` true) at `f0`.
    fn shelf(high: bool, f0: f64, gain_db: f64) -> Self {
        let a = 10f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * f0 / SAMPLE_RATE;
        let cos = w0.cos();
        // Slope 1: alpha = sin(w0) / 2 * sqrt(2).
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * w0.sin() / 2.0 * 2f64.sqrt();
        // A high shelf is the low shelf with the sign of the cos terms flipped.
        let s = if high { -1.0 } else { 1.0 };
        let b0 = a * ((a + 1.0) - s * (a - 1.0) * cos + two_sqrt_a_alpha);
        let b1 = s * 2.0 * a * ((a - 1.0) - s * (a + 1.0) * cos);
        let b2 = a * ((a + 1.0) - s * (a - 1.0) * cos - two_sqrt_a_alpha);
        let a0 = (a + 1.0) + s * (a - 1.0) * cos + two_sqrt_a_alpha;
        let a1 = -s * 2.0 * ((a - 1.0) + s * (a + 1.0) * cos);
        let a2 = (a + 1.0) + s * (a - 1.0) * cos - two_sqrt_a_alpha;
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }

    /// One sample through the filter (transposed direct form II).
    fn run(&self, x: f64, z: &mut [f64; 2]) -> f64 {
        let y = self.b0 * x + z[0];
        z[0] = self.b1 * x - self.a1 * y + z[1];
        z[1] = self.b2 * x - self.a2 * y;
        y
    }
}

/// The filters for one set of levels.
#[derive(Clone, Copy, Debug)]
struct Tone {
    settings: EqSettings,
    /// Linear gain applied before the shelves, to make room for a boost.
    pre: f64,
    bass: Biquad,
    treble: Biquad,
}

impl Tone {
    fn new(settings: EqSettings) -> Self {
        let headroom_db = f64::from(settings.bass.max(settings.treble).max(0));
        Self {
            settings,
            pre: 10f64.powf(-headroom_db / 20.0),
            bass: Biquad::shelf(false, BASS_HZ, settings.bass.into()),
            treble: Biquad::shelf(true, TREBLE_HZ, settings.treble.into()),
        }
    }
}

/// Filter memory for one channel: two values per biquad.
type ChannelState = [[f64; 2]; 2];

/// Applies the levels in `control` to `inner` (s16le, 48 kHz, stereo).
pub struct Equaliser {
    inner: Box<dyn PcmReader>,
    control: EqControl,
    tone: Option<Tone>,
    state: [ChannelState; 2],
    /// Bytes of a frame whose other bytes haven't been read yet.
    carry: Vec<u8>,
}

impl Equaliser {
    pub fn new(inner: Box<dyn PcmReader>, control: EqControl) -> Self {
        Self {
            inner,
            control,
            tone: None,
            state: Default::default(),
            carry: Vec::with_capacity(BYTES_PER_FRAME),
        }
    }

    /// The wrapped reader (test engines look through the wrapper).
    pub fn inner(&self) -> &dyn PcmReader {
        &*self.inner
    }

    /// The filters for the current levels, or `None` while flat. Going flat
    /// clears the filter memory, so the next boost starts from silence.
    fn current_tone(&mut self) -> Option<Tone> {
        let settings = self.control.get();
        if settings.is_flat() {
            self.tone = None;
            self.state = Default::default();
            return None;
        }
        if self.tone.is_none_or(|t| t.settings != settings) {
            self.tone = Some(Tone::new(settings));
        }
        self.tone
    }

    fn filter(&mut self, tone: &Tone, frames: &mut [[u8; BYTES_PER_FRAME]]) {
        for frame in frames {
            for (ch, sample) in frame.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let state = &mut self.state[ch];
                let x = f64::from(i16::from_le_bytes(*sample)) * tone.pre;
                let y = tone
                    .treble
                    .run(tone.bass.run(x, &mut state[0]), &mut state[1]);
                let y = y.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                *sample = y.to_le_bytes();
            }
        }
    }
}

#[async_trait]
impl PcmReader for Equaliser {
    async fn read(&mut self, buf: &mut [u8]) -> anyhow::Result<usize> {
        if buf.len() < BYTES_PER_FRAME {
            // Engines read far more than a frame; a tiny read can't keep frames whole.
            return self.inner.read(buf).await;
        }
        loop {
            let lead = self.carry.len();
            buf[..lead].copy_from_slice(&self.carry);
            let n = self.inner.read(&mut buf[lead..]).await?;
            self.carry.clear();
            if n == 0 {
                // The song ended; a partial frame is dropped.
                return Ok(0);
            }
            let total = lead + n;
            let whole = total - total % BYTES_PER_FRAME;
            self.carry.extend_from_slice(&buf[whole..total]);
            if whole == 0 {
                continue;
            }
            if let Some(tone) = self.current_tone() {
                let frames = buf[..whole].as_chunks_mut::<BYTES_PER_FRAME>().0;
                self.filter(&tone, frames);
            }
            return Ok(whole);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// Hands out the given chunks, one per read.
    struct Script(VecDeque<Vec<u8>>);

    #[async_trait]
    impl PcmReader for Script {
        async fn read(&mut self, buf: &mut [u8]) -> anyhow::Result<usize> {
            let Some(chunk) = self.0.pop_front() else {
                return Ok(0);
            };
            buf[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }

    fn bytes(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    fn samples(bytes: &[u8]) -> Vec<i16> {
        bytes
            .chunks(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect()
    }

    fn control(bass: i8, treble: i8) -> EqControl {
        let c = EqControl::default();
        c.set(EqSettings { bass, treble });
        c
    }

    async fn read_all(eq: &mut Equaliser, buf_len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut buf = vec![0u8; buf_len];
            let n = eq.read(&mut buf).await.unwrap();
            if n == 0 {
                return out;
            }
            assert_eq!(n % BYTES_PER_FRAME, 0, "reads stay frame-aligned");
            out.extend_from_slice(&buf[..n]);
        }
    }

    /// `secs` of a stereo sine at `hz`, `amp` peak, both channels.
    fn sine(hz: f64, amp: f64, secs: f64) -> Vec<i16> {
        let n = (SAMPLE_RATE * secs) as usize;
        (0..n)
            .flat_map(|i| {
                let v = (amp * (2.0 * PI * hz * i as f64 / SAMPLE_RATE).sin()).round() as i16;
                [v, v]
            })
            .collect()
    }

    fn rms(samples: &[i16]) -> f64 {
        let sum: f64 = samples.iter().map(|&s| f64::from(s).powi(2)).sum();
        (sum / samples.len() as f64).sqrt()
    }

    /// The level change, in dB, of a sine at `hz` through the given levels,
    /// measured after the filters have settled.
    async fn gain_db(hz: f64, bass: i8, treble: i8) -> f64 {
        let input = sine(hz, 4_000.0, 1.0);
        let chunks = bytes(&input)
            .chunks(4_096)
            .map(<[u8]>::to_vec)
            .collect::<VecDeque<_>>();
        let mut eq = Equaliser::new(Box::new(Script(chunks)), control(bass, treble));
        let output = samples(&read_all(&mut eq, 8_192).await);
        let settled = input.len() / 2;
        20.0 * (rms(&output[settled..]) / rms(&input[settled..])).log10()
    }

    #[tokio::test]
    async fn flat_passes_bytes_through_untouched() {
        let input: Vec<u8> = (0..=255u8).cycle().take(4_000).collect();
        let chunks = input.chunks(333).map(<[u8]>::to_vec).collect();
        let mut eq = Equaliser::new(Box::new(Script(chunks)), EqControl::default());
        assert_eq!(read_all(&mut eq, 1_000).await, input);
    }

    #[tokio::test]
    async fn bass_boost_lifts_low_tones_against_the_middle() {
        let low = gain_db(40.0, 6, 0).await;
        let mid = gain_db(1_000.0, 6, 0).await;
        assert!((low - mid - 6.0).abs() < 0.8, "low {low:.2} mid {mid:.2}");
        // The boost is paid for with headroom: nothing comes out louder.
        assert!(low < 0.3, "low {low:.2}");
        assert!((mid + 6.0).abs() < 0.5, "mid {mid:.2}");
    }

    #[tokio::test]
    async fn treble_boost_lifts_high_tones_against_the_middle() {
        let high = gain_db(16_000.0, 0, 6).await;
        let mid = gain_db(1_000.0, 0, 6).await;
        assert!(
            (high - mid - 6.0).abs() < 0.8,
            "high {high:.2} mid {mid:.2}"
        );
    }

    #[tokio::test]
    async fn cuts_lower_their_band_and_leave_the_middle() {
        let low = gain_db(40.0, -6, -6).await;
        let mid = gain_db(1_000.0, -6, -6).await;
        let high = gain_db(16_000.0, -6, -6).await;
        assert!((mid).abs() < 0.5, "mid {mid:.2}");
        assert!((low + 6.0).abs() < 0.8, "low {low:.2}");
        assert!((high + 6.0).abs() < 0.8, "high {high:.2}");
    }

    #[tokio::test]
    async fn loud_samples_saturate_instead_of_wrapping() {
        // A full-scale square wave rings past full scale through a cut shelf.
        let input: Vec<i16> = (0..48_000)
            .flat_map(|i| {
                let v = if (i / 100) % 2 == 0 {
                    i16::MAX
                } else {
                    i16::MIN
                };
                [v, v]
            })
            .collect();
        let mut eq = Equaliser::new(Box::new(Script([bytes(&input)].into())), control(-6, -6));
        let output = samples(&read_all(&mut eq, 1 << 20).await);
        assert_eq!(output.len(), input.len());
        // Each half-period starts with the input's sign: no wrap to the other rail.
        for (i, (&o, &x)) in output.iter().zip(&input).enumerate() {
            if x == i16::MAX {
                assert!(o > -10_000, "sample {i}: {o}");
            } else {
                assert!(o < 10_000, "sample {i}: {o}");
            }
        }
        assert!(output.contains(&i16::MAX) && output.contains(&i16::MIN));
    }

    #[tokio::test]
    async fn odd_chunks_keep_channels_apart() {
        // Left loud low tone, right silent; chunks split frames anywhere.
        let left = sine(40.0, 8_000.0, 0.5);
        let input: Vec<i16> = left.chunks(2).flat_map(|f| [f[0], 0]).collect();
        let chunks = bytes(&input).chunks(7).map(<[u8]>::to_vec).collect();
        let mut eq = Equaliser::new(Box::new(Script(chunks)), control(6, 6));
        let output = samples(&read_all(&mut eq, 1_001).await);
        assert_eq!(output.len(), input.len());
        assert!(output.iter().skip(1).step_by(2).all(|&r| r == 0));
        assert!(output.iter().step_by(2).any(|&l| l.abs() > 1_000));
    }

    #[tokio::test]
    async fn a_change_applies_to_the_reader_already_playing() {
        let ctl = EqControl::default();
        let tone = bytes(&sine(40.0, 4_000.0, 0.5));
        let chunks = [tone.clone(), tone.clone()].into();
        let mut eq = Equaliser::new(Box::new(Script(chunks)), ctl.clone());
        let mut buf = vec![0u8; tone.len()];
        let n = eq.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &tone[..], "flat at first");
        ctl.set(EqSettings {
            bass: -6,
            treble: 0,
        });
        let n = eq.read(&mut buf).await.unwrap();
        let after = samples(&buf[..n]);
        let half = after.len() / 2;
        let cut = 20.0 * (rms(&after[half..]) / rms(&samples(&tone)[half..])).log10();
        assert!((cut + 6.0).abs() < 1.0, "cut {cut:.2}");
    }

    #[test]
    fn settings_default_to_flat_and_round_trip() {
        let db = Db::in_memory();
        assert_eq!(eq_settings(&db).unwrap(), EqSettings::default());
        let s = EqSettings {
            bass: 4,
            treble: -3,
        };
        set_eq_settings(&db, s).unwrap();
        assert_eq!(eq_settings(&db).unwrap(), s);
    }

    #[test]
    fn invalid_or_large_stored_levels_are_fixed() {
        let db = Db::in_memory();
        db.set_setting(BASS_SETTING, "loud").unwrap();
        db.set_setting(TREBLE_SETTING, "40").unwrap();
        assert_eq!(eq_settings(&db).unwrap(), EqSettings { bass: 0, treble: 6 });
        db.set_setting(BASS_SETTING, "-99").unwrap();
        assert_eq!(eq_settings(&db).unwrap().bass, -6);
    }

    #[test]
    fn validity_is_plus_or_minus_six() {
        assert!(
            EqSettings {
                bass: 6,
                treble: -6
            }
            .is_valid()
        );
        assert!(!EqSettings { bass: 7, treble: 0 }.is_valid());
        assert!(
            !EqSettings {
                bass: 0,
                treble: -7
            }
            .is_valid()
        );
    }
}
