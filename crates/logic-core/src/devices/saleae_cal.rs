//! Saleae Logic 2's analog calibration for one Logic Pro, and the correction it describes.
//!
//! Logic 2 keeps a JSON file for each device it has seen. Edgewise reads the one for the
//! connected device where it is, and never copies it.

use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Range of a channel that has no calibration.
const NOMINAL_VOLTS: f64 = 10.6;
const SECTIONS: usize = 5;
/// Channels filtered together, so the compiler can use vector instructions.
pub const LANES: usize = 4;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
struct Coefficients {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChannelFilter {
    group_delay: f64,
    impulse_length: u64,
    df1_sos_coefficients: Vec<Coefficients>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VoltageRange {
    minimum_voltage: f64,
    maximum_voltage: f64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    device_id: String,
    #[serde(default)]
    calibration_date: String,
    full_scale_voltage_ranges: Vec<VoltageRange>,
    calibration_sets: HashMap<String, Vec<ChannelFilter>>,
}

#[derive(Deserialize)]
struct File {
    data: Data,
}

/// Turns raw converter codes of one channel into volts.
#[derive(Clone, Debug)]
pub struct Correction {
    min: f64,
    max: f64,
    /// Samples by which the filter delays the signal.
    pub delay: f64,
    /// Samples to throw away while the filter settles.
    pub settle: u64,
    sections: [Coefficients; SECTIONS],
}

impl Correction {
    pub fn nominal() -> Self {
        let pass = Coefficients { b0: 1.0, ..Default::default() };
        Correction { min: -NOMINAL_VOLTS, max: NOMINAL_VOLTS, delay: 0.0, settle: 0, sections: [pass; SECTIONS] }
    }
}

fn calibration_dirs() -> Vec<PathBuf> {
    let base = |var: &str, rest: &str| std::env::var_os(var).map(|v| PathBuf::from(v).join(rest).join("Logic/calibrations"));
    let dirs = if cfg!(target_os = "windows") {
        [base("APPDATA", ""), None]
    } else if cfg!(target_os = "macos") {
        [base("HOME", "Library/Application Support"), None]
    } else {
        [base("XDG_CONFIG_HOME", ""), base("HOME", ".config")]
    };
    dirs.into_iter().flatten().collect()
}

/// The newest usable calibration for the device with this serial number.
fn find(dirs: &[PathBuf], serial: u64) -> Option<Data> {
    let read = |path: &Path| -> Option<Data> {
        let file: File = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        (file.data.device_id.parse() == Ok(serial)).then_some(file.data)
    };
    dirs.iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "cal"))
        .filter_map(|p| read(&p))
        .max_by(|a, b| a.calibration_date.cmp(&b.calibration_date))
}

/// Corrections for these channels at an analog sample rate, or `None` when Logic 2 has no
/// complete calibration for the device.
pub fn corrections(serial: u64, samplerate: u64, channels: &[u8]) -> Option<Vec<Correction>> {
    corrections_in(&calibration_dirs(), serial, samplerate, channels)
}

fn corrections_in(dirs: &[PathBuf], serial: u64, samplerate: u64, channels: &[u8]) -> Option<Vec<Correction>> {
    let data = find(dirs, serial)?;
    let set = data.calibration_sets.get(&samplerate.to_string())?;
    channels
        .iter()
        .map(|&ch| {
            let (range, filter) = (data.full_scale_voltage_ranges.get(ch as usize)?, set.get(ch as usize)?);
            let c = Correction {
                min: range.minimum_voltage,
                max: range.maximum_voltage,
                delay: filter.group_delay,
                settle: filter.impulse_length,
                sections: filter.df1_sos_coefficients.as_slice().try_into().ok()?,
            };
            let sane = c.max > c.min && (0.0..=10_000.0).contains(&c.delay) && c.settle <= 100_000;
            sane.then_some(c)
        })
        .collect()
}

pub type Lane = [f64; LANES];

/// Second-order sections in sequence, for up to `LANES` channels at once.
pub struct LaneFilter {
    b: [[Lane; 3]; SECTIONS],
    a: [[Lane; 2]; SECTIONS],
    /// The transposed form of the documented formula, which gives the same output and
    /// needs only two values per section.
    state: [[Lane; 2]; SECTIONS],
    min: Lane,
    scale: Lane,
}

impl LaneFilter {
    pub fn new(channels: &[Correction]) -> Self {
        let pick = |f: &dyn Fn(&Correction) -> f64| -> Lane { std::array::from_fn(|l| channels.get(l).map_or(0.0, f)) };
        LaneFilter {
            b: std::array::from_fn(|s| [pick(&|c| c.sections[s].b0), pick(&|c| c.sections[s].b1), pick(&|c| c.sections[s].b2)]),
            a: std::array::from_fn(|s| [pick(&|c| c.sections[s].a1), pick(&|c| c.sections[s].a2)]),
            state: [[[0.0; LANES]; 2]; SECTIONS],
            min: pick(&|c| c.min),
            scale: pick(&|c| (c.max - c.min) / 4095.0),
        }
    }

    /// Filters samples of each channel and appends them as volts.
    pub fn run(&mut self, raw: &[Lane], out: &mut Vec<[f32; LANES]>) {
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            // SAFETY: the processor has AVX2.
            return unsafe { self.run_avx2(raw, out) };
        }
        self.run_inline(raw, out)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn run_avx2(&mut self, raw: &[Lane], out: &mut Vec<[f32; LANES]>) {
        self.run_inline(raw, out)
    }

    #[inline(always)]
    fn run_inline(&mut self, raw: &[Lane], out: &mut Vec<[f32; LANES]>) {
        // Kept in locals, so that they can stay in registers.
        let (a, b, mut state) = (self.a, self.b, self.state);
        out.reserve(raw.len());
        for raw in raw {
            let mut x = *raw;
            for s in 0..SECTIONS {
                let y = lanes(|l| state[s][0][l] + b[s][0][l] * x[l]);
                state[s][0] = lanes(|l| state[s][1][l] + b[s][1][l] * x[l] - a[s][0][l] * y[l]);
                state[s][1] = lanes(|l| b[s][2][l] * x[l] - a[s][1][l] * y[l]);
                x = y;
            }
            // Adding half and dropping the fraction rounds, as codes are positive once shifted.
            let code = lanes(|l| (x[l] + 2048.5).clamp(0.0, 1e6).floor());
            let volts = lanes(|l| self.min[l] + code[l] * self.scale[l]);
            out.push(std::array::from_fn(|l| volts[l] as f32));
        }
        self.state = state;
    }
}

#[inline(always)]
fn lanes(f: impl Fn(usize) -> f64) -> Lane {
    std::array::from_fn(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_cal(dir: &Path, name: &str, id: &str, date: &str, max: f64) {
        let sos = |b0: f64, a1: f64| serde_json::json!({"b0": b0, "b1": 0.1, "b2": 0, "a1": a1, "a2": 0.05});
        let filter = serde_json::json!({"groupDelay": 5, "impulseLength": 67,
            "df1SosCoefficients": [sos(0.9, -0.1), sos(0.8, 0.1), sos(0.7, 0.0), sos(1.1, -0.2), sos(1.0, 0.3)]});
        let j = serde_json::json!({"version": 1, "data": {"deviceId": id, "calibrationDate": date,
            "fullScaleVoltageRanges": vec![serde_json::json!({"minimumVoltage": -10.0, "maximumVoltage": max}); 16],
            "calibrationSets": {"1562500": vec![filter; 16]}}});
        std::fs::write(dir.join(name), j.to_string()).unwrap();
    }

    #[test]
    fn uses_the_newest_file_of_the_right_device() {
        let dir = std::env::temp_dir().join(format!("edgewise-cal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write_cal(&dir, "a.cal", "1234", "2024-01-01", 10.0);
        write_cal(&dir, "b.cal", "1234", "2025-01-01", 11.0);
        write_cal(&dir, "c.cal", "999", "2026-01-01", 12.0);
        std::fs::write(dir.join("d.cal"), "not json").unwrap();
        let dirs = [dir.join("missing"), dir.clone()];
        let c = corrections_in(&dirs, 1234, 1_562_500, &[0, 15]).unwrap();
        assert_eq!((c.len(), c[0].max, c[0].delay, c[0].settle), (2, 11.0, 5.0, 67));
        assert!(corrections_in(&dirs, 1, 1_562_500, &[0]).is_none(), "another device's file");
        assert!(corrections_in(&dirs, 1234, 50_000_000, &[0]).is_none(), "no such rate");
        assert!(corrections_in(&dirs, 1234, 1_562_500, &[16]).is_none());

        // The documented formula, one section after the other.
        let mut f = LaneFilter::new(&[Correction::nominal(), c[0].clone()]);
        let mut hist = [[0.0f64; 4]; SECTIONS];
        let mut out = Vec::new();
        for i in 0..500i32 {
            let raw = ((i * 37) % 4096 - 2048) as f64;
            let mut x = raw;
            for (s, h) in c[0].sections.iter().zip(&mut hist) {
                let y = s.b0 * x + s.b1 * h[0] + s.b2 * h[1] - s.a1 * h[2] - s.a2 * h[3];
                *h = [x, h[0], y, h[2]];
                x = y;
            }
            let want = -10.0 + (x.round() + 2048.0).max(0.0) / 4095.0 * 21.0;
            out.clear();
            f.run(&[[raw, raw, 0.0, 0.0]], &mut out);
            let got = out[0];
            assert!((got[1] as f64 - want).abs() < 1e-4, "sample {i}: {} {want}", got[1]);
            assert!((got[0] as f64 - (-10.6 + (raw + 2048.0) / 4095.0 * 21.2)).abs() < 1e-4);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
