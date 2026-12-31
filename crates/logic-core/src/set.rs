//! Captures from several devices on disk: one `.sr` file per device and a small `.ewset` index
//! that says how they line up.
//!
//! The index holds no device ids, serial numbers or folders. It may come from somebody else, so
//! everything read from it is checked, and it can only name files that lie beside it.

use crate::capture::{Capture, MAX_CHANNELS};
use crate::formats;
use crate::session::{sanitize_text, EdgewiseSession, MAX_SESSION_JSON_BYTES};
use crate::timeline::{Timeline, ANALOG_PER_DEVICE, MAX_DEVICES};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};

pub const SET_EXTENSION: &str = "ewset";
const SET_VERSION: u32 = 1;
/// Offsets beyond this many seconds are taken for damage.
const MAX_OFFSET_S: f64 = 7.0 * 86_400.0;

/// How one device lies against the clock device. Times are in seconds, so that they don't depend on a rate.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SetAlignment {
    /// Start as told by when the samples arrived.
    pub arrived_s: f64,
    /// Start set by the user, which replaces `arrived_s`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset_s: Option<f64>,
    pub ppm: f64,
    /// Points matched by the user, as (own sample, clock device sample).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub matched: Vec<(f64, f64)>,
}

impl SetAlignment {
    fn check(&mut self, max_ppm: f64) {
        let sane = |v: f64| v.is_finite() && v.abs() <= MAX_OFFSET_S;
        if !sane(self.arrived_s) {
            self.arrived_s = 0.0;
        }
        self.offset_s = self.offset_s.filter(|&v| sane(v));
        if !self.ppm.is_finite() || self.ppm.abs() > max_ppm {
            self.ppm = 0.0;
        }
        self.matched.retain(|(a, b)| a.is_finite() && b.is_finite());
        self.matched.truncate(2);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetDevice {
    name: String,
    file: String,
    /// Rate and channels, to keep the device's place if its file is missing.
    samplerate: u64,
    channels: usize,
    #[serde(flatten)]
    alignment: SetAlignment,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetIndex {
    version: u32,
    devices: Vec<SetDevice>,
    /// Axis position of the clock device's first sample, which the session's positions depend on.
    #[serde(default)]
    lead: u64,
    #[serde(default)]
    session: Option<EdgewiseSession>,
}

/// A device read back from a set.
pub struct LoadedDevice {
    pub name: String,
    pub capture: Capture,
    pub channel_names: Vec<String>,
    pub alignment: SetAlignment,
    /// Why its file couldn't be read. Its capture is then empty.
    pub problem: Option<String>,
}

pub struct LoadedSet {
    pub devices: Vec<LoadedDevice>,
    pub lead: u64,
    /// Not yet checked against the captures.
    pub session: Option<EdgewiseSession>,
}

pub fn is_set_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case(SET_EXTENSION))
}

/// A device name as part of a file name, on any system.
fn file_part(name: &str, device: usize) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_control() || r#"/\:*?"<>|"#.contains(c) { '_' } else { c })
        .take(64)
        .collect();
    let clean = clean.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if clean.is_empty() { format!("Device {}", device + 1) } else { clean.to_string() }
}

/// The index file followed by the capture file of each device.
pub fn set_files(path: &Path, names: &[String]) -> Vec<PathBuf> {
    let index = if is_set_path(path) { path.to_path_buf() } else { PathBuf::from(format!("{}.{SET_EXTENSION}", path.display())) };
    let stem = index.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut parts: Vec<String> = Vec::new();
    for (d, name) in names.iter().enumerate() {
        let base = file_part(name, d);
        let mut part = base.clone();
        let mut n = 2;
        while parts.iter().any(|p| p.to_lowercase() == part.to_lowercase()) {
            part = format!("{base} {n}");
            n += 1;
        }
        parts.push(part);
    }
    let files: Vec<PathBuf> = parts.iter().map(|p| index.with_file_name(format!("{stem} - {p}.sr"))).collect();
    [vec![index], files].concat()
}

/// True for the bare name of a `.sr` file, which can only lie in the folder of the index.
fn is_plain_sr_name(name: &str) -> bool {
    !name.contains(['/', '\\', ':', '\0'])
        && Path::new(name).file_name().is_some_and(|f| f == name)
        && name.to_lowercase().ends_with(".sr")
}

/// Saves everything on the timeline. `names` holds each device's channel names. Returns the files written.
pub fn save_set(
    path: &Path,
    t: &Timeline,
    lead: u64,
    alignment: Vec<SetAlignment>,
    names: &[Vec<String>],
    session: Option<EdgewiseSession>,
) -> Result<Vec<PathBuf>, String> {
    let device_names: Vec<String> = t.parts.iter().map(|p| p.name.clone()).collect();
    let files = set_files(path, &device_names);
    let mut devices = Vec::new();
    for (d, ((part, file), alignment)) in t.parts.iter().zip(&files[1..]).zip(alignment).enumerate() {
        formats::save_sr(&part.snap, &names[d], file)?;
        let name = sanitize_text(&part.name);
        devices.push(SetDevice {
            name: if name.is_empty() { format!("Device {}", d + 1) } else { name },
            file: file.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            samplerate: part.snap.meta.samplerate,
            channels: part.snap.meta.channels,
            alignment,
        });
    }
    // Written last: an index is only there if its captures are.
    let index = SetIndex { version: SET_VERSION, devices, lead, session };
    let text = serde_json::to_string_pretty(&index).map_err(|e| e.to_string())?;
    std::fs::write(&files[0], text).map_err(|e| format!("Saving {}: {e}", files[0].display()))?;
    Ok(files)
}

pub fn load_set(path: &Path, max_ppm: f64) -> Result<LoadedSet, String> {
    let e = |err: &dyn std::fmt::Display| format!("Opening {}: {err}", path.display());
    let file = std::fs::File::open(path).map_err(|x| e(&x))?;
    let mut raw = String::new();
    file.take(MAX_SESSION_JSON_BYTES + 1).read_to_string(&mut raw).map_err(|x| e(&x))?;
    if raw.len() as u64 > MAX_SESSION_JSON_BYTES {
        return Err(e(&"the file is too large"));
    }
    let index: SetIndex = serde_json::from_str(&raw).map_err(|x| e(&format!("not a set of captures ({x})")))?;
    if index.version != SET_VERSION {
        return Err(e(&format!("made by a newer version of Edgewise (format {})", index.version)));
    }
    if !(1..=MAX_DEVICES).contains(&index.devices.len()) {
        return Err(e(&format!("expected 1 to {MAX_DEVICES} devices, found {}", index.devices.len())));
    }
    let mut devices = Vec::new();
    for (d, mut dev) in index.devices.into_iter().enumerate() {
        dev.alignment.check(max_ppm);
        if !is_plain_sr_name(&dev.file) {
            return Err(e(&format!("\"{}\" is not the name of a .sr file in the same folder", dev.file)));
        }
        let read = formats::load_sr(&path.with_file_name(&dev.file)).and_then(|(cap, names)| {
            if cap.snapshot().analog.meta().len() > ANALOG_PER_DEVICE {
                return Err(format!("{} has too many analog channels", dev.file));
            }
            Ok((cap, names))
        });
        let missing = !path.with_file_name(&dev.file).exists();
        let (capture, channel_names, problem) = match read {
            Ok((cap, names)) => (cap, names, None),
            Err(why) => {
                let channels = dev.channels.clamp(1, MAX_CHANNELS);
                let why = if missing { format!("the file \"{}\" is missing", dev.file) } else { why };
                (Capture::new(dev.samplerate.max(1), channels), (0..channels).map(|i| format!("D{i}")).collect(), Some(why))
            }
        };
        let name = sanitize_text(&dev.name);
        devices.push(LoadedDevice {
            name: if name.is_empty() { format!("Device {}", d + 1) } else { name.chars().take(32).collect() },
            capture,
            channel_names,
            alignment: dev.alignment,
            problem,
        });
    }
    if devices.iter().all(|d| d.problem.is_some()) {
        let why: Vec<String> = devices.iter().filter_map(|d| d.problem.clone()).collect();
        return Err(e(&why.join("; ")));
    }
    Ok(LoadedSet { devices, lead: index.lead, session: index.session })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_safe_and_differ() {
        let names: Vec<String> = ["Pro/16", "pro_16", "..", "A0:\"x\""].map(String::from).to_vec();
        let files = set_files(Path::new("/tmp/x/run 1.ewset"), &names);
        let base: Vec<String> = files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(base, ["run 1.ewset", "run 1 - Pro_16.sr", "run 1 - pro_16 2.sr", "run 1 - Device 3.sr", "run 1 - A0__x_.sr"]);
        assert!(files.iter().all(|f| f.parent() == Some(Path::new("/tmp/x"))));
        // A dot in the name isn't taken for an extension.
        assert_eq!(set_files(Path::new("/tmp/v1.2"), &[])[0], Path::new("/tmp/v1.2.ewset"));
    }

    #[test]
    fn only_files_beside_the_index_are_accepted() {
        for bad in ["../a.sr", "/etc/a.sr", "x/a.sr", "x\\a.sr", "C:a.sr", "..", "", "passwd", "a.sr/"] {
            assert!(!is_plain_sr_name(bad), "{bad}");
        }
        assert!(is_plain_sr_name("run 1 - Demo.sr") && is_plain_sr_name("..a.SR"));
    }

    #[test]
    fn damaged_alignment_falls_back() {
        let mut a = SetAlignment { arrived_s: f64::INFINITY, offset_s: Some(1e300), ppm: 5000.0, matched: vec![(f64::NAN, 0.0), (1.0, 2.0)] };
        a.check(1000.0);
        assert_eq!(a, SetAlignment { matched: vec![(1.0, 2.0)], ..Default::default() });
    }
}
