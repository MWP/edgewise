//! Top-level state shared with the UI: current capture, acquisition thread,
//! and decoder instances. All methods are cheap except where noted; heavy
//! work runs on background threads.

use crate::analog::{AnalogChannelMeta, AnalogTiming};
use crate::analyze::{self, AnalogStats, Anomaly, AutoDetectResult, ChannelStats};
use crate::bursts::{self, SegmentDetail, SegmentPage};
use crate::capture::{Capture, Snapshot, MAX_CHANNELS};
use crate::contracts::{self, TimingContractResult, TimingContractRule};
use crate::decoders::{self, Annotation, DecoderConfig, FilteredPage, ProtocolFrame, TerminalLine};
use crate::devices;
#[cfg(feature = "hardware")]
use crate::devices::sigrok;
use crate::diff::{self, CaptureDiffReport, DiffAnchor, ReferenceCapture, ReferenceDecoder, ReferenceSummary, Reference};
use crate::pipeline::{self, PipelineSpec, PipelineTraceReport};
use crate::session::{EdgewiseSession, SegmentRuleMode};
use crate::set;
use crate::sim::{self, BusFormat, BusSpan, SimInspectResult, SimulationData, SimulationMeta, StateSpan};
use crate::recording::{Control, Group, Member, Publish, Recording};
use crate::timeline::{self, join_channel, split_analog, split_channel, Part, Placement, Timeline, ANALOG_PER_DEVICE, MAX_DEVICES};
use crate::trigger::{PulseTrigger, TriggerTerm};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::thread::JoinHandle;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartOptions {
    pub device_id: String,
    pub samplerate: u64,
    /// 0 = run until stopped.
    #[serde(default)]
    pub sample_limit: u64,
    #[serde(default)]
    pub trigger: Vec<TriggerTerm>,
    #[serde(default)]
    pub pulse_trigger: Option<PulseTrigger>,
    #[serde(default = "default_pre")]
    pub pretrigger: f64,
    /// Seconds kept before the trigger when `sample_limit` is 0.
    #[serde(default = "default_pre")]
    pub pretrigger_time: f64,
    /// Optional input logic threshold in volts (for hardware with programmable DACs such as SLogic16U3).
    #[serde(default)]
    pub voltage_threshold: Option<f64>,
    /// Inputs to record as analog; the device's default when missing.
    #[serde(default)]
    pub analog: Option<devices::AnalogSettings>,
    /// Digital channels to record, on devices with `digital_limits`; as many as fit when missing.
    /// With none, the capture is timed at the analog rate, which `samplerate` must then be.
    #[serde(default)]
    pub digital: Option<Vec<u8>>,
    /// Record again and again until stopped, each capture replacing the one before.
    /// Only for a single device that records into its own memory.
    #[serde(default)]
    pub repeat: bool,
    /// Two or more devices to record together. Each brings its own settings, so the
    /// single-device ones above are ignored except for the pre-trigger share and time.
    #[serde(default)]
    pub devices: Vec<DeviceStart>,
}

/// The settings of one device, alone or of several to record together.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStart {
    pub device_id: String,
    /// Short name shown with its channels.
    pub name: String,
    pub samplerate: u64,
    /// 0 = run until stopped.
    #[serde(default)]
    pub sample_limit: u64,
    /// Terms use the device's own channel numbers.
    #[serde(default)]
    pub trigger: Vec<TriggerTerm>,
    #[serde(default)]
    pub pulse_trigger: Option<PulseTrigger>,
    #[serde(default)]
    pub voltage_threshold: Option<f64>,
    #[serde(default)]
    pub analog: Option<devices::AnalogSettings>,
    #[serde(default)]
    pub digital: Option<Vec<u8>>,
    /// Known clock error against the fastest device, in parts per million.
    #[serde(default)]
    pub ppm: f64,
}

impl StartOptions {
    /// The settings for recording from a single device.
    fn single(&self) -> DeviceStart {
        DeviceStart {
            device_id: self.device_id.clone(),
            name: String::new(),
            samplerate: self.samplerate,
            sample_limit: self.sample_limit,
            trigger: self.trigger.clone(),
            pulse_trigger: self.pulse_trigger.clone(),
            voltage_threshold: self.voltage_threshold,
            analog: self.analog.clone(),
            digital: self.digital.clone(),
            ppm: 0.0,
        }
    }
}

fn default_pre() -> f64 {
    0.1
}

#[derive(Clone, Debug, Serialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum AcqState {
    #[default]
    Idle,
    Starting,
    Waiting,
    Running,
    Done,
    Error,
}

#[derive(Clone, Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub state: AcqState,
    pub message: String,
    pub samples: u64,
    pub samplerate: u64,
    pub channels: usize,
    pub trigger: Option<u64>,
    pub capture_id: u64,
    pub decoding: bool,
    pub decode_gen: u64,
    /// Seconds kept before the trigger when the memory cap cut the pre-trigger time short.
    pub pretrigger_kept: Option<f64>,
    /// Something the user should know about the last capture.
    pub notice: Option<String>,
    /// Active non-destructive glitch filter minimum pulse width in samples (0 = off).
    pub glitch_filter: u64,
    /// Captures a repeating run has finished; 0 for a single one.
    pub frames: u64,
    /// Why a repeating run kept its previous settings instead of the last ones it was given.
    pub rejected: Option<String>,
    /// Since when a repeating run waits for a trigger.
    #[serde(skip)]
    pub(crate) armed_at: Option<std::time::Instant>,
    /// Digital channels the capture recorded, when they aren't all, by number in the whole capture.
    pub recorded: Option<Vec<u8>>,
    /// Synchronized analog channels attached to the active capture.
    pub analog_channels: Vec<AnalogChannelMeta>,
    /// Each device of a capture from several devices; empty for a single one.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<DeviceStatus>,
    /// Axis position of the clock device's first sample: how much earlier another one began.
    #[serde(skip_serializing_if = "is_zero")]
    pub lead: u64,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// One device of a capture from several devices.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatus {
    pub name: String,
    pub state: AcqState,
    pub message: String,
    pub samples: u64,
    pub samplerate: u64,
    pub channels: usize,
    /// True for the device whose clock the time axis follows.
    pub clock: bool,
    /// Samples of the axis from the clock device's first sample to this device's first one.
    pub offset: f64,
    pub ppm: f64,
    /// Sample `n` is at axis position `start + n * step`.
    pub start: f64,
    pub step: f64,
    /// False while the offset only comes from when the samples arrived.
    pub aligned: bool,
    /// Edges matched by the user: with one the offset is set, with two the drift as well.
    pub matched: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoadedCapture {
    pub names: Vec<String>,
    pub session: Option<EdgewiseSession>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sim: Option<SimulationMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_samplerate: Option<bool>,
    /// Channel counts of the devices of a set, whose names follow each other in `names`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<usize>,
    /// What couldn't be read, if the rest could.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Measurement {
    pub high: bool,
    pub start: u64,
    pub end: u64,
    pub period: Option<u64>,
    pub high_time: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransitionStream {
    pub capture_id: u64,
    pub samplerate: u64,
    pub total_samples: u64,
    pub channels: usize,
    pub initial_value: u64,
    pub truncated: bool,
    pub transitions: Vec<(u64, u64)>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecoderFrames {
    pub capture_id: u64,
    pub samplerate: u64,
    pub total_samples: u64,
    pub busy: bool,
    pub frames: Vec<ProtocolFrame>,
}

#[cfg(not(target_arch = "wasm32"))]
struct Acquisition {
    runs: Vec<(Arc<Control>, JoinHandle<()>)>,
    repeat: bool,
}

/// One device's recording, or the only capture there is.
struct Recorded {
    name: String,
    raw: Arc<Capture>,
    /// `raw`, or a glitch-filtered copy of it.
    capture: Arc<Capture>,
    status: Arc<Mutex<Status>>,
    /// When the first sample arrived, on the computer's clock in seconds.
    began: Arc<Mutex<Option<f64>>>,
    /// Offset set by the user, in samples of the clock device; replaces the one from `began`.
    offset: Option<f64>,
    ppm: f64,
    /// Points matched by the user, as (own sample, clock device sample).
    matched: Vec<(f64, f64)>,
}

/// More clock error than this between two devices is taken for a wrongly matched edge.
const MAX_PPM: f64 = 1000.0;
/// Least distance of two matched points in device samples, for a drift good to 50 ppm.
const MIN_DRIFT_SPAN: f64 = 20_000.0;

impl Recorded {
    fn new(name: String, capture: Arc<Capture>, status: Arc<Mutex<Status>>, ppm: f64) -> Recorded {
        Recorded { name, raw: capture.clone(), capture, status, began: Arc::default(), offset: None, ppm, matched: Vec::new() }
    }
}

/// The names of a device's own channels, from a list indexed by channel number of the whole capture.
fn device_names(names: &[String], device: usize, part: &timeline::Part) -> Vec<String> {
    (0..part.snap.meta.channels.min(MAX_CHANNELS))
        .map(|c| {
            let name = names.get(device * MAX_CHANNELS + c).map(|n| n.trim()).filter(|n| !n.is_empty());
            name.map_or_else(|| format!("D{c}"), String::from)
        })
        .collect()
}

/// Channel names of each device as one list indexed by channel number.
fn by_channel_number(names: &[Vec<String>]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (d, own) in names.iter().enumerate() {
        out.resize(d * MAX_CHANNELS, String::new());
        out.extend(own.iter().cloned());
    }
    out
}

const SET_NEEDS_APP: &str = "Captures from several devices open in the desktop app only";

fn is_active(state: &AcqState) -> bool {
    matches!(state, AcqState::Starting | AcqState::Waiting | AcqState::Running)
}

/// The fastest device; the first of them if several are equally fast.
fn clock_device(rates: impl Iterator<Item = u64>) -> usize {
    rates.enumerate().fold((0, 0), |best, (i, r)| if r > best.1 { (i, r) } else { best }).0
}

#[cfg(not(target_arch = "wasm32"))]
impl Acquisition {
    fn stop(self) {
        self.runs.iter().for_each(|(control, _)| control.stop());
        for (_, thread) in self.runs {
            let _ = thread.join();
        }
    }
}

/// Waiting for a trigger between the captures of a repeating run is shown after this long.
const SHOW_WAITING: std::time::Duration = std::time::Duration::from_millis(500);

/// An empty capture for a device's channels, and how many digital ones it has.
pub(crate) fn new_capture(driver: &dyn devices::Driver, samplerate: u64) -> (Arc<Capture>, usize) {
    let channels = driver.channels();
    let cap = Arc::new(Capture::new(samplerate, channels));
    cap.set_recorded(driver.recorded());
    let analog = driver.analog_channels();
    if !analog.is_empty() {
        cap.set_analog_channels(analog, "V");
        if let Some(rate) = driver.analog_samplerate() {
            cap.set_analog_timing(AnalogTiming { step: samplerate as f64 / rate as f64, offset: 0.0 });
        }
    }
    (cap, channels)
}

/// Hands the settings to the driver, and refuses what it can't do. Returns the analog trigger.
pub(crate) fn prepare(driver: &mut dyn devices::Driver, d: &DeviceStart, pretrigger: f64) -> Result<Option<(usize, devices::AnalogTrigger)>, String> {
    driver.prepare(d)?;
    check_trigger(driver, &d.trigger, d.pulse_trigger.as_ref())?;
    let analog = analog_trigger(driver, d)?;
    if driver.block_mode() {
        driver.check_block(&devices::BlockRequest { settings: d, pretrigger })?;
    }
    if let Some(v) = d.voltage_threshold {
        driver.set_voltage_threshold(v);
    }
    Ok(analog)
}

/// Refuses a trigger on a channel that won't be recorded.
fn check_trigger(driver: &dyn devices::Driver, trigger: &[TriggerTerm], pulse: Option<&PulseTrigger>) -> Result<(), String> {
    let Some(mask) = driver.recorded() else { return Ok(()) };
    let used = trigger.iter().map(|t| t.channel).chain(pulse.map(|p| p.channel));
    match used.into_iter().find(|&c| c < 64 && mask >> c & 1 == 0) {
        Some(c) => Err(format!("The trigger uses D{c}, which isn't being recorded")),
        None => Ok(()),
    }
}

/// The analog trigger of a device, with the position of its channel among the recorded ones.
fn analog_trigger(driver: &dyn devices::Driver, d: &DeviceStart) -> Result<Option<(usize, devices::AnalogTrigger)>, String> {
    let Some((settings, t)) = d.analog.as_ref().and_then(|a| Some((a, a.trigger?))) else { return Ok(None) };
    if !d.trigger.is_empty() || d.pulse_trigger.is_some() {
        return Err("A device can trigger on an analog level or on digital channels, not on both".into());
    }
    let before: std::collections::BTreeSet<u8> = settings.channels.iter().copied().filter(|&c| c < t.channel).collect();
    if before.len() >= driver.analog_channels().len() {
        return Err(format!("The device can't trigger on A{}", t.channel));
    }
    Ok(Some((before.len(), t)))
}

enum DecoderSource {
    Native(DecoderConfig),
    External {
        kind: String,
        name: String,
        row_names: Vec<String>,
    },
}

impl DecoderSource {
    fn kind_name(&self) -> &str {
        match self {
            DecoderSource::Native(c) => c.kind_name(),
            DecoderSource::External { name, kind, .. } => {
                if name.is_empty() { kind.as_str() } else { name.as_str() }
            }
        }
    }

    fn row_names(&self) -> Vec<String> {
        match self {
            DecoderSource::Native(c) => c.rows().into_iter().map(String::from).collect(),
            DecoderSource::External { row_names, .. } => row_names.clone(),
        }
    }

    fn native(&self) -> Option<&DecoderConfig> {
        match self {
            DecoderSource::Native(c) => Some(c),
            DecoderSource::External { .. } => None,
        }
    }
}

struct Decoder {
    source: DecoderSource,
    /// Device whose samples an external decoder reads.
    device: usize,
    rows: Arc<RwLock<Vec<Vec<Annotation>>>>,
    frames: Arc<RwLock<Vec<ProtocolFrame>>>,
    cancel: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
}

pub struct Engine {
    fw_dirs: Mutex<Vec<PathBuf>>,
    #[cfg(feature = "hardware")]
    sigrok_path: Mutex<Option<PathBuf>>,
    #[cfg(feature = "hardware")]
    sigrok_cli: Mutex<Option<sigrok::Cli>>,
    /// Result of the last rescan, reused by every listing.
    #[cfg(feature = "hardware")]
    sigrok_devices: Mutex<Vec<sigrok::SigrokDevice>>,
    /// Never empty; more than one after recording from several devices.
    parts: Arc<Mutex<Vec<Recorded>>>,
    glitch_filter_samples: AtomicU64,
    capture_id: Arc<AtomicU64>,
    #[cfg(not(target_arch = "wasm32"))]
    acq: Mutex<Option<Acquisition>>,
    status: Arc<Mutex<Status>>,
    decoders: Mutex<HashMap<u32, Decoder>>,
    next_decoder: AtomicU64,
    decode_gen: Arc<AtomicU64>,
    reference: Mutex<Option<Reference>>,
    sim: Mutex<Option<Arc<SimulationData>>>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    pub fn new() -> Engine {
        let initial = Arc::new(Capture::new(1_000_000, 8));
        let status = Arc::new(Mutex::new(Status::default()));
        Engine {
            fw_dirs: Mutex::new(Vec::new()),
            #[cfg(feature = "hardware")]
            sigrok_path: Mutex::new(None),
            #[cfg(feature = "hardware")]
            sigrok_cli: Mutex::new(None),
            #[cfg(feature = "hardware")]
            sigrok_devices: Mutex::new(Vec::new()),
            parts: Arc::new(Mutex::new(vec![Recorded::new(String::new(), initial, status.clone(), 0.0)])),
            glitch_filter_samples: AtomicU64::new(0),
            capture_id: Arc::default(),
            #[cfg(not(target_arch = "wasm32"))]
            acq: Mutex::new(None),
            status,
            decoders: Mutex::new(HashMap::new()),
            next_decoder: AtomicU64::new(1),
            decode_gen: Arc::new(AtomicU64::new(0)),
            reference: Mutex::new(None),
            sim: Mutex::new(None),
        }
    }

    pub fn set_firmware_dirs(&self, dirs: Vec<PathBuf>) {
        *self.fw_dirs.lock() = dirs;
    }

    /// Copies the missing firmware `file` and what belongs to it out of an installed Saleae
    /// Logic 2 into the first firmware folder. Call only after the user has agreed to the copy.
    #[cfg(feature = "hardware")]
    pub fn import_saleae_firmware(&self, source_path: Option<PathBuf>, file: &str) -> Result<usize, String> {
        devices::saleae::import_file_from_logic2(&self.fw_dirs.lock(), source_path.as_deref(), file)
    }

    /// Path to use for `sigrok-cli` instead of searching for it.
    #[cfg(feature = "hardware")]
    pub fn set_sigrok_path(&self, path: Option<PathBuf>) {
        *self.sigrok_path.lock() = path;
    }

    /// Cheap: never runs `sigrok-cli`; sigrok devices come from the last rescan.
    pub fn list_devices(&self) -> Vec<devices::DeviceInfo> {
        #[cfg(feature = "hardware")]
        {
            devices::list(&self.fw_dirs.lock(), &self.sigrok_devices.lock())
        }
        #[cfg(not(feature = "hardware"))]
        {
            devices::list_demo_only()
        }
    }

    /// Slow (up to ~10 s): locates `sigrok-cli`, scans for its devices, then lists.
    #[cfg(feature = "hardware")]
    pub fn rescan_devices(&self) -> Vec<devices::DeviceInfo> {
        devices::sump::clear_retry_cache();
        self.rescan_with(std::env::var("EDGEWISE_SIGROK_DRIVERS").ok().as_deref(), &sigrok::TIMEOUTS);
        self.list_devices()
    }

    #[cfg(not(feature = "hardware"))]
    pub fn rescan_devices(&self) -> Vec<devices::DeviceInfo> {
        self.list_devices()
    }

    #[cfg(feature = "hardware")]
    fn rescan_with(&self, extra: Option<&str>, t: &sigrok::Timeouts) {
        let given = self.sigrok_path.lock().clone();
        let candidates = sigrok::candidates(std::env::var_os("PATH").as_deref());
        // No engine lock is held while sigrok-cli runs.
        let cli = sigrok::locate(given.as_deref(), &candidates, t);
        let found = match &cli {
            Some(c) => sigrok::scan(c, &sigrok::allowed_drivers(&c.drivers, extra), t),
            None => vec![],
        };
        *self.sigrok_cli.lock() = cli;
        *self.sigrok_devices.lock() = found;
    }

    /// The `sigrok-cli` found by the last rescan, or where to download it.
    #[cfg(feature = "hardware")]
    pub fn sigrok_status(&self) -> sigrok::Status {
        sigrok::Status::of(self.sigrok_cli.lock().as_ref())
    }

    /// Enumerate host serial ports for manual OLS/SUMP connection (never opens or probes ports).
    #[cfg(feature = "hardware")]
    pub fn list_serial_ports(&self) -> Vec<devices::sump::SerialPortEntry> {
        devices::sump::list_serial_ports()
    }

    /// Explicitly probe a serial port for an OLS/SUMP analyzer and register it on success.
    #[cfg(feature = "hardware")]
    pub fn connect_serial_device(&self, port_name: &str, baud_rate: u32) -> Result<devices::DeviceInfo, String> {
        devices::sump::connect_serial_device(port_name, baud_rate)
    }

    /// Disconnect and unregister a previously connected OLS/SUMP serial device.
    #[cfg(feature = "hardware")]
    pub fn disconnect_serial_device(&self, device_id: &str) -> bool {
        devices::sump::disconnect_serial_device(device_id)
    }

    /// Update the remembered paired USB serial devices used for automatic reconnect.
    #[cfg(feature = "hardware")]
    pub fn set_paired_serial_devices(&self, entries: Vec<devices::sump::PairedSerialDevice>) {
        devices::sump::set_paired_serial_devices(entries);
    }

    /// Return actionable diagnostics for plugged-in paired USB serial devices that
    /// failed to open or did not respond to SUMP.
    #[cfg(feature = "hardware")]
    pub fn list_paired_serial_issues(&self) -> Vec<devices::sump::PairedSerialIssue> {
        devices::sump::list_paired_serial_issues()
    }

    /// The only device's recording, or the first one's.
    pub fn snapshot(&self) -> Snapshot {
        self.parts.lock()[0].capture.snapshot()
    }

    /// Everything recorded, on one time axis.
    pub fn timeline(&self) -> Timeline {
        self.timeline_and_lead().0
    }

    fn timeline_and_lead(&self) -> (Timeline, f64) {
        let parts = self.parts.lock();
        if let [only] = &parts[..] {
            return (Timeline::single(only.capture.snapshot()), 0.0);
        }
        let snaps: Vec<Snapshot> = parts.iter().map(|p| p.capture.snapshot()).collect();
        let clock = clock_device(snaps.iter().map(|s| s.meta.samplerate));
        let rate = snaps[clock].meta.samplerate;
        let offsets = self.offsets(&parts, clock, rate);
        // Whole samples, so that the clock device's own samples keep whole positions.
        let lead = offsets.iter().zip(&snaps).filter(|(_, s)| s.len > 0).fold(0.0f64, |l, (o, _)| l.max(-o)).ceil();
        let parts: Vec<Part> = parts
            .iter()
            .zip(snaps)
            .zip(offsets)
            .enumerate()
            .map(|(i, ((p, snap), offset))| Part {
                name: p.name.clone(),
                at: Placement::new(offset + lead, rate, snap.meta.samplerate, if i == clock { 0.0 } else { p.ppm }),
                snap,
            })
            .collect();
        let trigger = parts.iter().filter_map(|p| p.snap.meta.trigger.map(|t| p.at.to_axis(t))).min();
        (Timeline { parts, samplerate: rate, trigger }, lead)
    }

    fn offsets(&self, parts: &[Recorded], clock: usize, rate: u64) -> Vec<f64> {
        let zero = *parts[clock].began.lock();
        parts
            .iter()
            .enumerate()
            .map(|(i, p)| match (p.offset, *p.began.lock(), zero) {
                _ if i == clock => 0.0,
                (Some(o), ..) => o,
                (None, Some(b), Some(z)) => (b - z) * rate as f64,
                _ => 0.0,
            })
            .collect()
    }

    /// True while any device is starting, waiting for a trigger or recording.
    fn recording(&self) -> bool {
        self.parts.lock().iter().any(|p| is_active(&p.status.lock().state))
    }

    fn replace_capture(&self, cap: Arc<Capture>) {
        self.replace_capture_with_sim(cap, None);
    }

    fn replace_capture_with_sim(&self, cap: Arc<Capture>, sim: Option<Arc<SimulationData>>) {
        self.replace_parts(vec![Recorded::new(String::new(), cap, self.status.clone(), 0.0)]);
        *self.sim.lock() = sim;
    }

    fn replace_parts(&self, parts: Vec<Recorded>) {
        *self.parts.lock() = parts;
        *self.sim.lock() = None;
        self.glitch_filter_samples.store(0, Ordering::Relaxed);
        self.capture_id.fetch_add(1, Ordering::Relaxed);
    }

    /// Apply or clear a non-destructive glitch filter (min pulse width in samples of the time axis; 0 = raw capture).
    pub fn set_glitch_filter(&self, min_samples: u64) {
        if self.recording() {
            return;
        }
        let steps: Vec<f64> = self.timeline().parts.iter().map(|p| p.at.step).collect();
        let raw: Vec<Arc<Capture>> = self.parts.lock().iter().map(|p| p.raw.clone()).collect();
        let min_samples = if min_samples <= 1 { 0 } else { min_samples };
        self.glitch_filter_samples.store(min_samples, Ordering::Relaxed);
        let next: Vec<Arc<Capture>> = raw
            .iter()
            .zip(steps)
            .map(|(raw, step)| match (min_samples as f64 / step).round() as u64 {
                0 | 1 => raw.clone(),
                n => Arc::new(analyze::glitch_filter(&raw.snapshot(), n)),
            })
            .collect();
        for (p, next) in self.parts.lock().iter_mut().zip(next) {
            p.capture = next;
        }
        self.capture_id.fetch_add(1, Ordering::Relaxed);
    }

    /// Override the active capture's sample rate in Hz (e.g. for `.sr` files omitting
    /// `samplerate` metadata). Ignored while live acquisition is active or when `rate == 0`.
    pub fn set_samplerate(&self, rate: u64) {
        if rate == 0 {
            return;
        }
        if self.recording() {
            return;
        }
        {
            // Devices recorded together know their rates.
            let parts = self.parts.lock();
            let [only] = &parts[..] else { return };
            only.raw.set_samplerate(rate);
            only.capture.set_samplerate(rate);
        }
        self.capture_id.fetch_add(1, Ordering::Relaxed);
    }

    fn open_device(&self, id: &str) -> Result<Box<dyn devices::Driver>, String> {
        #[cfg(feature = "hardware")]
        {
            let fw = self.fw_dirs.lock().clone();
            devices::open(id, &fw, &self.sigrok_devices.lock())
        }
        #[cfg(not(feature = "hardware"))]
        {
            devices::open_demo_only(id)
        }
    }

    pub fn start(&self, opts: StartOptions) -> Result<(), String> {
        self.stop();
        if opts.devices.len() > 1 {
            return self.start_together(opts);
        }
        let mut driver = self.open_device(&opts.device_id)?;
        if opts.repeat && !driver.block_mode() {
            return Err("This device can't repeat captures".into());
        }
        let settings = opts.single();
        driver.set_sample_limit(opts.sample_limit);
        let analog_trigger = prepare(&mut *driver, &settings, opts.pretrigger)?;
        let (cap, channels) = new_capture(&*driver, opts.samplerate);
        self.replace_capture(cap.clone());
        {
            let mut st = self.status.lock();
            st.state = AcqState::Starting;
            st.message.clear();
            st.pretrigger_kept = None;
            st.notice = None;
            st.frames = 0;
            st.rejected = None;
            st.armed_at = None;
        }
        let publish = opts.repeat.then(|| {
            let (parts, id) = (self.parts.clone(), self.capture_id.clone());
            let publish: Publish = Box::new(move |capture| {
                if let Some(p) = parts.lock().first_mut() {
                    p.raw = capture.clone();
                    p.capture = capture;
                }
                id.fetch_add(1, Ordering::Relaxed);
            });
            publish
        });
        self.run(vec![Recording {
            driver,
            capture: cap,
            channels,
            settings,
            analog_trigger,
            pretrigger: opts.pretrigger,
            pretrigger_time: opts.pretrigger_time,
            status: self.status.clone(),
            control: Arc::default(),
            member: None,
            publish,
        }])
    }

    fn start_together(&self, opts: StartOptions) -> Result<(), String> {
        if cfg!(target_arch = "wasm32") {
            return Err("Recording from several devices needs the desktop app".into());
        }
        if opts.repeat {
            return Err("Only a single device can repeat captures".into());
        }
        let devs = opts.devices;
        if devs.len() > MAX_DEVICES {
            return Err(format!("At most {MAX_DEVICES} devices can record together"));
        }
        if let Some(d) = devs.iter().enumerate().find_map(|(i, d)| devs[..i].iter().any(|e| e.device_id == d.device_id).then_some(d)) {
            return Err(format!("{} is selected twice", d.name));
        }
        // Opened before anything is replaced, so that a missing device leaves the last capture alone.
        let mut drivers = Vec::new();
        for d in &devs {
            let mut driver = self.open_device(&d.device_id).map_err(|e| format!("{}: {e}", d.name))?;
            let streaming = !driver.is_buffered();
            // Streaming devices send some samples that aren't kept, so only the feeder counts those.
            driver.set_sample_limit(if streaming { 0 } else { d.sample_limit });
            let analog_trigger = prepare(&mut *driver, d, opts.pretrigger).map_err(|e| format!("{}: {e}", d.name))?;
            if driver.analog_channels().len() > ANALOG_PER_DEVICE {
                return Err(format!("{} has too many analog channels to record with others", d.name));
            }
            drivers.push((driver, streaming, analog_trigger));
        }
        let controls: Vec<Arc<Control>> = devs.iter().map(|_| Arc::default()).collect();
        let group = Arc::new(Group::new(
            drivers.iter().map(|d| d.1).collect(),
            devs.iter().zip(&drivers).map(|(d, (_, _, a))| !d.trigger.is_empty() || d.pulse_trigger.is_some() || a.is_some()).collect(),
            controls.clone(),
        ));
        drivers.iter().enumerate().filter(|(_, d)| d.0.block_mode()).for_each(|(i, _)| group.prepares(i));
        let mut parts = Vec::new();
        let mut runs = Vec::new();
        for (index, ((d, (driver, streaming, analog_trigger)), control)) in devs.into_iter().zip(drivers).zip(controls).enumerate() {
            let (cap, channels) = new_capture(&*driver, d.samplerate);
            let status = Arc::new(Mutex::new(Status { state: AcqState::Starting, ..Status::default() }));
            let part = Recorded::new(d.name.clone(), cap.clone(), status.clone(), d.ppm);
            runs.push(Recording {
                driver,
                capture: cap,
                channels,
                analog_trigger,
                pretrigger: opts.pretrigger,
                pretrigger_time: opts.pretrigger_time,
                status,
                control,
                member: Some(Member { group: group.clone(), index, began: part.began.clone(), streaming, ppm: d.ppm }),
                settings: d,
                publish: None,
            });
            parts.push(part);
        }
        self.replace_parts(parts);
        self.run(runs)
    }

    fn run(&self, recordings: Vec<Recording>) -> Result<(), String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut acq = Acquisition { runs: Vec::new(), repeat: recordings.iter().any(|r| r.publish.is_some()) };
            for r in recordings {
                let control = r.control.clone();
                let thread = std::thread::Builder::new().name("acquisition".into()).spawn(move || r.run());
                match thread {
                    Ok(t) => acq.runs.push((control, t)),
                    Err(e) => {
                        acq.stop();
                        return Err(e.to_string());
                    }
                }
            }
            *self.acq.lock() = Some(acq);
        }
        #[cfg(target_arch = "wasm32")]
        recordings.into_iter().for_each(Recording::run);
        Ok(())
    }

    /// New settings for a repeating run, used from its next capture on. Those the device can't
    /// do are left out and explained in `Status::rejected`. Ignored when nothing repeats.
    pub fn update(&self, opts: StartOptions) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(a) = self.acq.lock().as_ref().filter(|a| a.repeat) {
            a.runs[0].0.change(opts.single(), opts.pretrigger);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = opts;
    }

    pub fn stop(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(a) = self.acq.lock().take() {
            a.stop();
        }
    }

    /// Swap in an empty capture and go back to `idle`. Ignored while a capture is in progress.
    /// Ends the capture and closes devices that stay open between captures.
    pub fn shutdown(&self) {
        self.stop();
        devices::shutdown();
    }

    pub fn clear(&self) {
        if self.recording() {
            return;
        }
        let empty: Vec<Recorded> = {
            let parts = self.parts.lock();
            let one = parts.len() == 1;
            parts
                .iter()
                .map(|p| {
                    let meta = p.capture.snapshot().meta;
                    let status = if one { self.status.clone() } else { Arc::default() };
                    Recorded::new(p.name.clone(), Arc::new(Capture::new(meta.samplerate, meta.channels)), status, p.ppm)
                })
                .collect()
        };
        self.replace_parts(empty);
        let mut st = self.status.lock();
        st.state = AcqState::Idle;
        st.message.clear();
        st.pretrigger_kept = None;
        st.notice = None;
    }

    pub fn status(&self) -> Status {
        let (t, lead) = self.timeline_and_lead();
        let mut st = if t.parts.len() == 1 { self.status.lock().clone() } else { self.joint_status(&t, lead) };
        if st.state == AcqState::Running && st.armed_at.is_some_and(|t| t.elapsed() > SHOW_WAITING) {
            st.state = AcqState::Waiting;
        }
        st.samples = t.len();
        st.samplerate = t.samplerate;
        st.channels = t.parts[0].snap.meta.channels;
        st.trigger = t.trigger;
        st.capture_id = self.capture_id.load(Ordering::Relaxed);
        st.decoding = self.decoders.lock().values().any(|d| d.busy.load(Ordering::Relaxed));
        st.decode_gen = self.decode_gen.load(Ordering::Relaxed);
        st.glitch_filter = self.glitch_filter_samples.load(Ordering::Relaxed);
        st.recorded = t.parts.iter().any(|p| p.snap.meta.recorded.is_some()).then(|| {
            let each = |(d, p): (usize, &Part)| p.snap.meta.recorded_channels().map(|c| join_channel(d, c as u8)).collect::<Vec<_>>();
            t.parts.iter().enumerate().flat_map(each).collect()
        });
        st.analog_channels = t
            .parts
            .iter()
            .enumerate()
            .flat_map(|(d, p)| {
                p.snap.analog.meta().into_iter().map(move |m| AnalogChannelMeta { index: timeline::join_analog(d, m.index), ..m })
            })
            .collect();
        st
    }

    /// Status of a capture from several devices, which ends when the last of them does.
    fn joint_status(&self, t: &Timeline, lead: f64) -> Status {
        let clock = clock_device(t.parts.iter().map(|p| p.snap.meta.samplerate));
        let parts = self.parts.lock();
        let each: Vec<Status> = parts.iter().map(|p| p.status.lock().clone()).collect();
        let any = |s: AcqState| each.iter().any(|e| e.state == s);
        let state = [AcqState::Running, AcqState::Waiting, AcqState::Starting, AcqState::Done, AcqState::Error, AcqState::Idle]
            .into_iter()
            .find(|s| any(s.clone()))
            .unwrap_or_default();
        let named = |f: &dyn Fn(&Status) -> Option<String>| -> Vec<String> {
            each.iter().zip(&t.parts).filter_map(|(s, p)| f(s).map(|m| format!("{}: {m}", p.name))).collect()
        };
        let failures = named(&|s| (s.state == AcqState::Error).then(|| s.message.clone()));
        let progress = named(&|s| (is_active(&s.state) && !s.message.is_empty()).then(|| s.message.clone()));
        // Low memory stops all devices for the same reason, so it is told once.
        let mut notices: Vec<String> = each.iter().filter_map(|s| s.notice.clone()).collect();
        notices.dedup();
        let message = if state == AcqState::Error { failures.join(". ") } else { progress.join(". ") };
        if state != AcqState::Error {
            notices.extend(failures);
        }
        Status {
            message,
            notice: (!notices.is_empty()).then(|| notices.join(". ")),
            pretrigger_kept: each.iter().filter_map(|s| s.pretrigger_kept).reduce(f64::min),
            lead: lead as u64,
            devices: t
                .parts
                .iter()
                .zip(parts.iter())
                .zip(&each)
                .enumerate()
                .map(|(i, ((p, r), s))| DeviceStatus {
                    name: p.name.clone(),
                    state: s.state.clone(),
                    message: s.message.clone(),
                    samples: p.snap.len,
                    samplerate: p.snap.meta.samplerate,
                    channels: p.snap.meta.channels,
                    clock: i == clock,
                    offset: p.at.offset - lead,
                    ppm: if i == clock { 0.0 } else { r.ppm },
                    start: p.at.offset,
                    step: p.at.step,
                    aligned: i == clock || r.offset.is_some(),
                    matched: r.matched.len(),
                })
                .collect(),
            state,
            ..Status::default()
        }
    }

    /// Moves a device on the time axis: its first sample comes `offset` samples of the clock device
    /// after the clock device's first one.
    pub fn set_device_offset(&self, device: usize, offset: f64) -> Result<(), String> {
        if !offset.is_finite() {
            return Err("The offset isn't a number".into());
        }
        self.realign(device, |p, now| {
            p.offset = Some(offset);
            for m in &mut p.matched {
                m.1 += offset - now;
            }
            Ok(())
        })
    }

    /// Puts a device back to where its samples' arrival time places it, without drift.
    pub fn reset_device_alignment(&self, device: usize) -> Result<(), String> {
        self.realign(device, |p, _| {
            (p.offset, p.ppm) = (None, 0.0);
            p.matched.clear();
            Ok(())
        })
    }

    /// Moves `device` so that its edge at axis position `own` (on `own_channel`) falls on the edge at `other`
    /// on another device. With `second`, the point matched before stays in place and the device's
    /// clock is corrected instead.
    pub fn match_edges(&self, own_channel: u8, own: u64, other_channel: u8, other: u64, second: bool) -> Result<(), String> {
        let (device, other_device) = (split_channel(own_channel).0, split_channel(other_channel).0);
        if device == other_device {
            return Err("Choose edges on two different devices".into());
        }
        let (t, lead) = self.timeline_and_lead();
        // An edge lies between the sample that shows it and the one before, so half a sample earlier.
        let edge = |d: usize, pos: u64| t.part(d).and_then(|p| Some((p.at, p.at.sample_at(pos)? as f64 - 0.5)));
        let ((_, n), (at, m)) = edge(device, own).zip(edge(other_device, other)).ok_or("There is no edge")?;
        let target = at.exact(m) - lead;
        let nominal = t.samplerate as f64 / t.part(device).map_or(1, |p| p.snap.meta.samplerate).max(1) as f64;
        self.realign(device, |p, _| {
            if !second {
                p.offset = Some(target - n * nominal * (1.0 + p.ppm / 1e6));
                p.matched = vec![(n, target)];
                return Ok(());
            }
            let &(n1, target1) = p.matched.first().ok_or("Match a first edge before adding a second point")?;
            if (n - n1).abs() < MIN_DRIFT_SPAN {
                let ms = MIN_DRIFT_SPAN * nominal / t.samplerate as f64 * 1e3;
                return Err(format!("The second point has to be at least {ms:.1} ms from the first"));
            }
            let step = (target - target1) / (n - n1);
            let ppm = (step / nominal - 1.0) * 1e6;
            if ppm.abs() > MAX_PPM {
                return Err(format!("These edges would mean a clock error of {ppm:.0} ppm, so they are probably not the same event"));
            }
            (p.offset, p.ppm) = (Some(target1 - n1 * step), ppm);
            p.matched = vec![(n1, target1), (n, target)];
            Ok(())
        })
    }

    /// Changes where a device lies; `change` also gets its present offset.
    fn realign(&self, device: usize, change: impl FnOnce(&mut Recorded, f64) -> Result<(), String>) -> Result<(), String> {
        if self.recording() {
            return Err("Wait until the capture has ended".into());
        }
        let mut parts = self.parts.lock();
        let rates: Vec<u64> = parts.iter().map(|p| p.capture.snapshot().meta.samplerate).collect();
        let clock = clock_device(rates.iter().copied());
        if device >= parts.len() || device == clock {
            return Err("The device that sets the time axis can't be moved".into());
        }
        let now = self.offsets(&parts, clock, rates[clock])[device];
        change(&mut parts[device], now)?;
        // Everything read through the axis has moved, decoder results included.
        self.decode_gen.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Renames a device of the current capture.
    pub fn set_device_name(&self, device: usize, name: &str) {
        if let Some(p) = self.parts.lock().get_mut(device) {
            p.name = name.to_string();
        }
    }

    /// Pulse under `sample`. Positions and lengths are on the time axis.
    pub fn measure(&self, channel: u8, sample: u64) -> Option<Measurement> {
        let t = self.timeline();
        let (part, m) = t.channel(channel)?;
        let (s, at) = (&part.snap, part.at);
        let sample = at.sample_at(sample).filter(|&i| i < s.len)?;
        let high = s.get(sample) & m != 0;
        let start = s.prev_change(m, sample).unwrap_or(0);
        let next = s.next_change(m, sample);
        let end = next.unwrap_or(s.len);
        let next2 = next.and_then(|n| s.next_change(m, n));
        let (period, high_time) = match (s.prev_change(m, sample).is_some(), next, next2) {
            (true, Some(n), Some(n2)) => {
                let p = n2 - start;
                let first = n - start;
                Some((p, if high { first } else { p - first })).unzip()
            }
            _ => (None, None),
        };
        let length = |n: u64| (n as f64 * at.step).round() as u64;
        Some(Measurement {
            high,
            start: at.to_axis(start),
            end: at.to_axis(end),
            period: period.map(length),
            high_time: high_time.map(length),
        })
    }

    /// Next edge after axis position `from`, or the last one before it.
    pub fn find_edge(&self, channel: u8, from: u64, forward: bool) -> Option<u64> {
        let t = self.timeline();
        if forward {
            t.next_change(channel, from)
        } else {
            t.prev_change(channel, from.saturating_sub(1))
        }
    }

    /// First and last transition of the burst at `sample` on a channel.
    pub fn burst_at(&self, channel: u8, sample: u64, max_gap: f64, tolerance: f64) -> Option<(u64, u64)> {
        let t = self.timeline();
        let (p, m) = t.channel(channel)?;
        let own = |len: f64| (len / p.at.step).ceil() as u64;
        let i = p.at.sample_at(sample)?;
        let (a, b) = p.snap.burst_at(m, i, own(max_gap), own(tolerance), 10_000)?;
        Some((p.at.to_axis(a), p.at.to_axis(b)))
    }

    /// One device's recording, for calls that use its own sample numbers.
    pub fn device_snapshot(&self, device: usize) -> Snapshot {
        self.parts.lock().get(device).map_or_else(Snapshot::empty, |p| p.capture.snapshot())
    }

    pub fn analog_value_at(&self, channel: usize, sample: u64) -> Option<f32> {
        let (device, ch) = split_analog(channel);
        let t = self.timeline();
        let p = t.part(device)?;
        p.snap.analog.value_at(ch, p.at.sample_at(sample)?)
    }

    pub fn analog_range(&self, channel: usize, start: u64, end: u64) -> Option<(f32, f32)> {
        let (device, ch) = split_analog(channel);
        let t = self.timeline();
        let p = t.part(device)?;
        let (a, b) = p.at.range(start, end);
        p.snap.analog.range(ch, a, b)
    }

    pub fn load(&self, path: &std::path::Path) -> Result<Vec<String>, String> {
        self.load_with_session(path).map(|r| r.names)
    }

    pub fn load_with_session(&self, path: &std::path::Path) -> Result<LoadedCapture, String> {
        self.load_with_session_and_rate(path, None)
    }

    /// Load a capture file from disk with an optional sample rate override (for `.sr` files
    /// omitting `samplerate` metadata).
    pub fn load_with_session_and_rate(
        &self,
        path: &std::path::Path,
        rate_override: Option<u64>,
    ) -> Result<LoadedCapture, String> {
        if sim::is_sim_file(path) {
            return self.load_sim(path, None);
        }
        if set::is_set_path(path) {
            return self.load_set(path);
        }
        self.stop();
        let (cap, names, session, has_samplerate) = if crate::formats::is_csv_path(path) {
            let (c, n) = crate::formats::load_csv(path)?;
            if let Some(r) = rate_override {
                c.set_samplerate(r);
            }
            (c, n, None, None)
        } else {
            let loaded = crate::formats::load_sr_with_rate_override(path, rate_override)?;
            (loaded.capture, loaded.names, loaded.session, Some(loaded.has_samplerate))
        };
        self.replace_capture(Arc::new(cap));
        {
            let mut st = self.status.lock();
            st.state = AcqState::Done;
            st.message.clear();
            st.pretrigger_kept = None;
            st.notice = None;
        }
        if let Some(ref s) = session {
            if s.glitch_filter > 1 {
                self.set_glitch_filter(s.glitch_filter);
            }
        }
        Ok(LoadedCapture { names, session, sim: None, has_samplerate, devices: Vec::new(), notice: None })
    }

    /// Load a `.sr`, `.csv`, `.fst`, `.vcd`, or `.ghw` capture from raw bytes (used by the web viewer).
    pub fn load_session_bytes(&self, bytes: &[u8], label: &str) -> Result<LoadedCapture, String> {
        self.load_session_bytes_with_rate(bytes, label, None)
    }

    /// Opens a capture from several devices, together with the files it names.
    fn load_set(&self, path: &std::path::Path) -> Result<LoadedCapture, String> {
        let loaded = set::load_set(path, MAX_PPM)?;
        self.stop();
        let rates: Vec<u64> = loaded.devices.iter().map(|d| d.capture.snapshot().meta.samplerate).collect();
        let clock = clock_device(rates.iter().copied());
        let counts: Vec<usize> = loaded.devices.iter().map(|d| d.channel_names.len()).collect();
        let names: Vec<Vec<String>> = loaded.devices.iter().map(|d| d.channel_names.clone()).collect();
        let mut problems = Vec::new();
        let mut parts = Vec::new();
        for d in loaded.devices {
            let status = Status { state: if d.problem.is_some() { AcqState::Error } else { AcqState::Done }, ..Default::default() };
            let mut part = Recorded::new(d.name, Arc::new(d.capture), Arc::new(Mutex::new(status)), d.alignment.ppm);
            part.began = Arc::new(Mutex::new(Some(d.alignment.arrived_s)));
            part.offset = d.alignment.offset_s.map(|s| s * rates[clock] as f64);
            part.matched = d.alignment.matched;
            if let Some(why) = d.problem {
                problems.push(format!("{}: {why}", part.name));
                part.status.lock().message = why;
            }
            parts.push(part);
        }
        self.replace_parts(parts);
        let (t, lead) = self.timeline_and_lead();
        let session = loaded.session.map(|mut s| {
            // The axis starts elsewhere if the earliest device is missing.
            s.shift(lead as i64 - loaded.lead.min(i64::MAX as u64) as i64);
            let channels: Vec<usize> = counts.iter().enumerate().flat_map(|(d, n)| (0..*n).map(move |c| d * MAX_CHANNELS + c)).collect();
            s.sanitize_channels(&channels, &by_channel_number(&names), Some(t.len()));
            s
        });
        if let Some(n) = session.as_ref().map(|s| s.glitch_filter).filter(|&n| n > 1) {
            self.set_glitch_filter(n);
        }
        Ok(LoadedCapture {
            names: names.concat(),
            session,
            sim: None,
            has_samplerate: None,
            devices: counts,
            notice: (!problems.is_empty()).then(|| problems.join(". ")),
        })
    }

    /// Saves a capture from several devices: an index and one `.sr` file for each. `names` is
    /// indexed by channel number. Returns the files written.
    pub fn save_set(&self, path: &std::path::Path, names: &[String], session: Option<EdgewiseSession>) -> Result<Vec<std::path::PathBuf>, String> {
        if self.recording() {
            return Err("Wait until the capture has ended".into());
        }
        let (t, lead) = self.timeline_and_lead();
        let alignment = {
            let parts = self.parts.lock();
            let clock = clock_device(t.parts.iter().map(|p| p.snap.meta.samplerate));
            let zero = parts[clock].began.lock().unwrap_or(0.0);
            parts
                .iter()
                .enumerate()
                .map(|(i, p)| set::SetAlignment {
                    arrived_s: p.began.lock().map_or(0.0, |b| b - zero),
                    offset_s: p.offset.filter(|_| i != clock).map(|o| o / t.samplerate as f64),
                    ppm: if i == clock { 0.0 } else { p.ppm },
                    matched: p.matched.clone(),
                })
                .collect()
        };
        let own: Vec<Vec<String>> = t.parts.iter().enumerate().map(|(d, p)| device_names(names, d, p)).collect();
        let session = session.map(|mut s| {
            let channels: Vec<usize> =
                own.iter().enumerate().flat_map(|(d, n)| (0..n.len()).map(move |c| d * MAX_CHANNELS + c)).collect();
            s.trigger_sample = s.trigger_sample.or(t.trigger);
            s.sanitize_channels(&channels, names, Some(t.len()));
            s
        });
        set::save_set(path, &t, lead as u64, alignment, &own, session)
    }

    /// Names of the recorded devices; empty for a capture from a single one.
    pub fn recorded_devices(&self) -> Vec<String> {
        let parts = self.parts.lock();
        if parts.len() > 1 { parts.iter().map(|p| p.name.clone()).collect() } else { Vec::new() }
    }

    /// Exports what is recorded as VCD, with all devices lined up. `names` is indexed by channel number.
    pub fn export_vcd(&self, path: &std::path::Path, names: &[String]) -> Result<(), String> {
        let t = self.timeline();
        if let [only] = &t.parts[..] {
            return crate::formats::export_vcd(&only.snap, names, path);
        }
        let own: Vec<Vec<String>> = t.parts.iter().enumerate().map(|(d, p)| device_names(names, d, p)).collect();
        crate::formats::export_vcd_timeline(&t, &own, path)
    }

    /// Load a `.sr`, `.csv`, `.fst`, `.vcd`, or `.ghw` capture from raw bytes with an optional
    /// sample rate override (useful for `.sr` archives omitting `samplerate` metadata).
    pub fn load_session_bytes_with_rate(
        &self,
        bytes: &[u8],
        label: &str,
        rate_override: Option<u64>,
    ) -> Result<LoadedCapture, String> {
        if sim::is_sim_filename(label) {
            return self.load_sim_bytes(bytes, label, None);
        }
        if set::is_set_path(std::path::Path::new(label)) {
            return Err(SET_NEEDS_APP.into());
        }
        self.stop();
        let (cap, names, session, has_samplerate) = if crate::formats::is_csv_filename(label) {
            let (c, n) = crate::formats::load_csv_bytes(bytes, label)?;
            if let Some(r) = rate_override {
                c.set_samplerate(r);
            }
            (c, n, None, None)
        } else {
            let loaded = crate::formats::load_sr_bytes_with_rate(bytes, label, rate_override)?;
            (loaded.capture, loaded.names, loaded.session, Some(loaded.has_samplerate))
        };
        self.replace_capture(Arc::new(cap));
        {
            let mut st = self.status.lock();
            st.state = AcqState::Done;
            st.message.clear();
            st.pretrigger_kept = None;
            st.notice = None;
        }
        if let Some(ref s) = session {
            if s.glitch_filter > 1 {
                self.set_glitch_filter(s.glitch_filter);
            }
        }
        Ok(LoadedCapture { names, session, sim: None, has_samplerate, devices: Vec::new(), notice: None })
    }

    // ---- simulation waveforms (wellen: FST, VCD, GHW) ----

    /// Fast header-only inspection of a `.fst`, `.vcd`, or `.ghw` file for the Signal Picker.
    pub fn inspect_sim(&self, path: &std::path::Path) -> Result<SimInspectResult, String> {
        sim::inspect_sim_file(path)
    }

    /// Fast header-only inspection of a `.fst`, `.vcd`, or `.ghw` buffer in memory.
    pub fn inspect_sim_bytes(&self, bytes: &[u8], label: &str) -> Result<SimInspectResult, String> {
        sim::inspect_sim_bytes(bytes, label)
    }

    /// Lazily load selected (or smart-default) scalar pins and multi-bit bus tracks
    /// from a `.fst`, `.vcd`, or `.ghw` simulation buffer in memory.
    pub fn load_sim_bytes(
        &self,
        bytes: &[u8],
        label: &str,
        selected_vars: Option<&[usize]>,
    ) -> Result<LoadedCapture, String> {
        self.stop();
        let loaded = sim::load_sim_bytes(bytes, label, selected_vars)?;
        let sim_meta = loaded.sim_data.meta();
        self.replace_capture_with_sim(Arc::new(loaded.capture), Some(Arc::new(loaded.sim_data)));
        {
            let mut st = self.status.lock();
            st.state = AcqState::Done;
            st.message.clear();
            st.pretrigger_kept = None;
            st.notice = None;
        }
        Ok(LoadedCapture {
            names: loaded.channel_names,
            session: None,
            sim: Some(sim_meta),
            has_samplerate: None,
            devices: Vec::new(),
            notice: None,
        })
    }

    /// Lazily load selected (or smart-default) scalar pins and multi-bit bus tracks
    /// from a `.fst`, `.vcd`, or `.ghw` simulation trace via `wellen`.
    pub fn load_sim(
        &self,
        path: &std::path::Path,
        selected_vars: Option<&[usize]>,
    ) -> Result<LoadedCapture, String> {
        self.stop();
        let loaded = sim::load_sim_file(path, selected_vars)?;
        let sim_meta = loaded.sim_data.meta();
        self.replace_capture_with_sim(Arc::new(loaded.capture), Some(Arc::new(loaded.sim_data)));
        {
            let mut st = self.status.lock();
            st.state = AcqState::Done;
            st.message.clear();
            st.pretrigger_kept = None;
            st.notice = None;
        }
        Ok(LoadedCapture {
            names: loaded.channel_names,
            session: None,
            sim: Some(sim_meta),
            has_samplerate: None,
            devices: Vec::new(),
            notice: None,
        })
    }

    pub fn sim_meta(&self) -> Option<SimulationMeta> {
        self.sim.lock().as_ref().map(|s| s.meta())
    }

    pub fn scalar_states(
        &self,
        channel: usize,
        start: u64,
        end: u64,
        min_w: f64,
        limit: usize,
    ) -> Vec<StateSpan> {
        let Some(sim) = self.sim.lock().clone() else {
            return Vec::new();
        };
        sim.query_scalar_states(channel, start, end, min_w, limit)
    }

    pub fn bus_spans(
        &self,
        bus_id: u32,
        start: u64,
        end: u64,
        min_w: f64,
        format: BusFormat,
        limit: usize,
    ) -> Vec<BusSpan> {
        let Some(sim) = self.sim.lock().clone() else {
            return Vec::new();
        };
        sim.query_bus_spans(bus_id, start, end, min_w, format, limit)
    }

    pub fn bus_value_at(&self, bus_id: u32, sample: u64, format: BusFormat) -> Option<BusSpan> {
        let sim = self.sim.lock().clone()?;
        sim.bus_value_at(bus_id, sample, format)
    }

    // ---- signal intelligence, stats & exports ----

    pub fn channel_stats(&self, start: u64, end: u64) -> Vec<ChannelStats> {
        let mut all = Vec::new();
        for (d, p) in self.timeline().parts.iter().enumerate() {
            let (a, b) = p.at.range(start, end);
            all.extend(analyze::channel_stats(&p.snap, a, b).into_iter().map(|s| ChannelStats { channel: join_channel(d, s.channel), ..s }));
        }
        all
    }

    pub fn analog_stats(&self, start: u64, end: u64) -> Vec<AnalogStats> {
        let mut all = Vec::new();
        for (d, p) in self.timeline().parts.iter().enumerate() {
            let (a, b) = p.at.range(start, end);
            all.extend(analyze::analog_stats(&p.snap, a, b).into_iter().map(|s| AnalogStats { channel: timeline::join_analog(d, s.channel), ..s }));
        }
        all
    }

    pub fn auto_detect(&self) -> AutoDetectResult {
        self.auto_detect_with_names(&[])
    }

    pub fn auto_detect_with_names(&self, names: &[String]) -> AutoDetectResult {
        let t = self.timeline();
        if t.parts.len() == 1 {
            return analyze::auto_detect_with_names(&t.parts[0].snap, names);
        }
        let mut out = AutoDetectResult { channels: vec![], protocols: vec![] };
        for (device, p) in t.parts.iter().enumerate() {
            let own = |c: u8| timeline::join_channel(device, c);
            let place = |cfg: &DecoderConfig| diff::remap_channels_with(cfg, &|c| Some(own(c))).unwrap_or_else(|| cfg.clone());
            let mut one = analyze::auto_detect_with_names(&p.snap, &device_names(names, device, p));
            one.channels.iter_mut().for_each(|c| c.channel = own(c.channel));
            for d in &mut one.protocols {
                d.detail = format!("{} · {}", p.name, d.detail);
                d.channels.iter_mut().for_each(|c| *c = own(*c));
                d.suggested_names.iter_mut().for_each(|n| n.channel = own(n.channel));
                d.config = place(&d.config);
                for s in &mut d.suggested_stacks {
                    s.configs.iter_mut().for_each(|c| *c = place(c));
                }
            }
            out.channels.extend(one.channels);
            out.protocols.extend(one.protocols);
        }
        out
    }

    pub fn detect_uart_baud(&self, channel: u8, invert: bool) -> Option<f64> {
        let (device, ch) = split_channel(channel);
        analyze::detect_uart_baud(&self.device_snapshot(device), ch, invert)
    }

    fn snapshot_decoder_data(&self, filter_id: Option<u32>) -> Vec<(u32, String, Vec<String>, Vec<Vec<Annotation>>)> {
        let decs = self.decoders.lock();
        let mut list: Vec<(u32, String, Vec<String>, Arc<RwLock<Vec<Vec<Annotation>>>>)> = decs
            .iter()
            .filter(|(&id, _)| filter_id.map_or(true, |want| want == id))
            .map(|(&id, d)| {
                (
                    id,
                    d.source.kind_name().to_string(),
                    d.source.row_names(),
                    d.rows.clone(),
                )
            })
            .collect();
        drop(decs);
        list.sort_by_key(|x| x.0);
        list.into_iter()
            .map(|(id, name, rnames, rows)| {
                let rows = self.decoder_placement(id).place_rows(&rows.read());
                (id, name, rnames, rows)
            })
            .collect()
    }

    fn snapshot_reference_decoders(&self, channel_names: &[String]) -> Vec<ReferenceDecoder> {
        let decs = self.decoders.lock();
        let mut list: Vec<(u32, DecoderConfig, Arc<RwLock<Vec<Vec<Annotation>>>>)> = decs
            .iter()
            .filter_map(|(&id, d)| Some((id, d.source.native()?.clone(), d.rows.clone())))
            .collect();
        drop(decs);
        list.sort_by_key(|x| x.0);
        list.into_iter()
            .map(|(id, config, rows)| ReferenceDecoder {
                id,
                kind: config.kind_name().to_string(),
                label: diff::decoder_label(&config, channel_names),
                row_names: config.rows().into_iter().map(String::from).collect(),
                config,
                rows: rows.read().clone(),
            })
            .collect()
    }

    // ---- capture diff (Golden vs. Suspect) ----

    /// Every device with its own channel names, and decoders in its own channel numbers and samples.
    fn current_devices<'a>(&self, t: &'a Timeline, names: &[String]) -> Vec<diff::CurrentDevice<'a>> {
        let mut out: Vec<diff::CurrentDevice> = t
            .parts
            .iter()
            .enumerate()
            .map(|(d, part)| diff::CurrentDevice { part, channels: device_names(names, d, part), decoders: vec![] })
            .collect();
        for mut dec in self.snapshot_reference_decoders(&[]) {
            let Some(c) = out.get_mut(self.decoder_device(dec.id)) else { continue };
            if let Ok(Some((_, cfg))) = diff::on_device(&dec.config) {
                dec.config = cfg;
            }
            dec.label = diff::decoder_label(&dec.config, &c.channels);
            c.decoders.push(dec);
        }
        out
    }

    pub fn pin_reference(&self, marker_a: Option<u64>, channel_names: Vec<String>) -> Result<ReferenceSummary, String> {
        if self.recording() {
            return Err("Stop capture before pinning Golden Reference".into());
        }
        let t = self.timeline();
        if t.is_empty() {
            return Err("No capture samples to pin as Golden Reference".into());
        }
        if t.parts.len() > 1 {
            let label = format!("Capture #{}", self.capture_id.load(Ordering::Relaxed));
            let devices = self
                .current_devices(&t, &channel_names)
                .into_iter()
                .map(|c| diff::ReferenceDevice {
                    name: c.part.name.clone(),
                    at: c.part.at,
                    cap: ReferenceCapture {
                        capture: Arc::new(diff::freeze_snapshot(&c.part.snap)),
                        samplerate: c.part.snap.meta.samplerate,
                        trigger: c.part.snap.meta.trigger,
                        marker_a: None,
                        channels: c.channels,
                        decoders: c.decoders,
                        source_label: label.clone(),
                        from_file: false,
                    },
                })
                .collect();
            let reference = Reference { devices, samplerate: t.samplerate, trigger: t.trigger, marker_a: marker_a.filter(|&m| m < t.len()) };
            let summary = reference.summary();
            *self.reference.lock() = Some(reference);
            return Ok(summary);
        }
        let snap = t.parts[0].snap.clone();
        let ch_count = snap.meta.channels.min(MAX_CHANNELS);
        let channels: Vec<String> = (0..ch_count)
            .map(|i| {
                channel_names
                    .get(i)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| format!("D{i}"))
            })
            .collect();
        let decoders = self.snapshot_reference_decoders(&channels);
        let frozen = Arc::new(diff::freeze_snapshot(&snap));
        let cap_id = self.capture_id.load(Ordering::Relaxed);
        let ref_cap = ReferenceCapture {
            capture: frozen,
            samplerate: snap.meta.samplerate,
            trigger: snap.meta.trigger,
            marker_a: marker_a.filter(|&m| m < snap.len),
            channels,
            decoders,
            source_label: format!("Capture #{cap_id}"),
            from_file: false,
        };
        let summary = diff::build_summary(&ref_cap);
        *self.reference.lock() = Some(Reference::single(ref_cap));
        Ok(summary)
    }

    pub fn load_reference_file(&self, path: &std::path::Path) -> Result<ReferenceSummary, String> {
        self.load_reference_file_with_signals(path, None)
    }

    pub fn load_reference_file_with_signals(
        &self,
        path: &std::path::Path,
        selected_vars: Option<&[usize]>,
    ) -> Result<ReferenceSummary, String> {
        let source_label = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(String::from)
            .unwrap_or_else(|| path.display().to_string());
        if set::is_set_path(path) {
            let other = Engine::new();
            let loaded = other.load_set(path)?;
            let mut rest = &loaded.names[..];
            let names: Vec<Vec<String>> = loaded
                .devices
                .iter()
                .map(|&n| {
                    let (own, after) = rest.split_at(n);
                    rest = after;
                    own.to_vec()
                })
                .collect();
            let marker_a = loaded.session.as_ref().and_then(|s| s.markers.a).map(|m| m as u64);
            other.pin_reference(marker_a, by_channel_number(&names))?;
            let mut reference = other.reference.lock().take().ok_or("The set holds nothing to compare with")?;
            for d in &mut reference.devices {
                d.cap.source_label = source_label.clone();
                d.cap.from_file = true;
            }
            let summary = reference.summary();
            *self.reference.lock() = Some(reference);
            return Ok(summary);
        }
        let (cap, channels) = if sim::is_sim_file(path) {
            let loaded = sim::load_sim_file(path, selected_vars)?;
            (loaded.capture, loaded.channel_names)
        } else if crate::formats::is_csv_path(path) {
            crate::formats::load_csv(path)?
        } else {
            crate::formats::load_sr(path)?
        };
        let snap = cap.snapshot();
        if snap.len == 0 {
            return Err("Reference file contains 0 samples".into());
        }
        if snap.meta.channels == 0 {
            return Err("Reference simulation contains 0 scalar channels to compare".into());
        }
        let ref_cap = ReferenceCapture {
            capture: Arc::new(cap),
            samplerate: snap.meta.samplerate,
            trigger: snap.meta.trigger,
            marker_a: None,
            channels,
            decoders: Vec::new(),
            source_label,
            from_file: true,
        };
        let summary = diff::build_summary(&ref_cap);
        *self.reference.lock() = Some(Reference::single(ref_cap));
        Ok(summary)
    }

    pub fn load_reference_bytes(
        &self,
        bytes: &[u8],
        label: &str,
        selected_vars: Option<&[usize]>,
    ) -> Result<ReferenceSummary, String> {
        let (cap, channels) = if sim::is_sim_filename(label) {
            let loaded = sim::load_sim_bytes(bytes, label, selected_vars)?;
            (loaded.capture, loaded.channel_names)
        } else if crate::formats::is_csv_filename(label) {
            crate::formats::load_csv_bytes(bytes, label)?
        } else {
            let (cap, names, _) = crate::formats::load_sr_bytes(bytes, label)?;
            (cap, names)
        };
        let snap = cap.snapshot();
        if snap.len == 0 {
            return Err("Reference file contains 0 samples".into());
        }
        if snap.meta.channels == 0 {
            return Err("Reference simulation contains 0 scalar channels to compare".into());
        }
        let ref_cap = ReferenceCapture {
            capture: Arc::new(cap),
            samplerate: snap.meta.samplerate,
            trigger: snap.meta.trigger,
            marker_a: None,
            channels,
            decoders: Vec::new(),
            source_label: label.to_string(),
            from_file: true,
        };
        let summary = diff::build_summary(&ref_cap);
        *self.reference.lock() = Some(Reference::single(ref_cap));
        Ok(summary)
    }

    pub fn clear_reference(&self) {
        *self.reference.lock() = None;
    }

    pub fn reference_status(&self) -> Option<ReferenceSummary> {
        self.reference.lock().as_ref().map(Reference::summary)
    }

    pub fn reference_render(
        &self,
        start_s: f64,
        spp_s: f64,
        width: u32,
        anchor: DiffAnchor,
        cur_marker_a: Option<u64>,
        cur_channels: Vec<String>,
        device: usize,
    ) -> Option<Vec<u64>> {
        let reference = self.reference.lock().clone()?;
        let t = self.timeline();
        if t.parts.len() > 1 || reference.devices.len() > 1 {
            let cur = self.current_devices(&t, &cur_channels);
            return diff::render_joint_reference(&reference, &t, &cur, device, start_s, spp_s, width as usize, anchor, cur_marker_a);
        }
        diff::render_reference(
            &reference.devices[0].cap,
            &t.parts[0].snap,
            start_s,
            spp_s,
            width as usize,
            anchor,
            cur_marker_a,
            &cur_channels,
        )
    }

    pub fn compute_diff(
        &self,
        anchor: DiffAnchor,
        cur_marker_a: Option<u64>,
        tol_ns: f64,
        cur_channels: Vec<String>,
        per_burst_resync: bool,
    ) -> Result<CaptureDiffReport, String> {
        let reference = self
            .reference
            .lock()
            .clone()
            .ok_or_else(|| "No Golden Reference set".to_string())?;
        let t = self.timeline();
        if t.parts.len() > 1 || reference.devices.len() > 1 {
            let cur = self.current_devices(&t, &cur_channels);
            return diff::compute_joint_diff(&reference, &t, &cur, anchor, cur_marker_a, tol_ns, per_burst_resync);
        }
        let cur_decoders = self.snapshot_reference_decoders(&cur_channels);
        diff::compute_diff(
            &reference.devices[0].cap,
            &t.parts[0].snap,
            &cur_decoders,
            anchor,
            cur_marker_a,
            tol_ns,
            &cur_channels,
            per_burst_resync,
        )
    }

    // ---- timing contracts (Setup/Hold & Handshake Verifier) ----

    pub fn suggest_timing_contracts(&self) -> Vec<TimingContractRule> {
        let decs: Vec<(u32, DecoderConfig)> = self
            .decoders
            .lock()
            .iter()
            .filter_map(|(&id, d)| Some((id, d.source.native()?.clone())))
            .collect();
        contracts::suggest_on(&self.timeline(), &decs)
    }

    pub fn evaluate_timing_contracts(
        &self,
        rules: Vec<TimingContractRule>,
        start_sample: Option<u64>,
        end_sample: Option<u64>,
    ) -> Vec<TimingContractResult> {
        contracts::evaluate_on(&self.timeline(), &rules, start_sample, end_sample)
    }

    // ---- bus pipeline tracer (Cross-Protocol Causality & End-to-End Latency) ----

    fn snapshot_decoder_configs_and_rows(&self) -> Vec<(u32, DecoderConfig, Vec<Vec<Annotation>>)> {
        let decs = self.decoders.lock();
        let mut list: Vec<(u32, DecoderConfig, Arc<RwLock<Vec<Vec<Annotation>>>>)> = decs
            .iter()
            .filter_map(|(&id, d)| Some((id, d.source.native()?.clone(), d.rows.clone())))
            .collect();
        drop(decs);
        list.sort_by_key(|x| x.0);
        list.into_iter()
            .map(|(id, cfg, rows)| {
                let rows = self.decoder_placement(id).place_rows(&rows.read());
                (id, cfg, rows)
            })
            .collect()
    }

    pub fn suggest_pipelines(&self, channel_names: Vec<String>) -> Vec<PipelineSpec> {
        let decs: Vec<(u32, DecoderConfig)> = self
            .decoders
            .lock()
            .iter()
            .filter_map(|(&id, d)| Some((id, d.source.native()?.clone())))
            .collect();
        pipeline::suggest_on(&self.timeline(), &decs, &channel_names)
    }

    pub fn trace_pipeline(&self, spec: PipelineSpec) -> PipelineTraceReport {
        let decoders = self.snapshot_decoder_configs_and_rows();
        let mut report = pipeline::trace_on(&self.timeline(), &decoders, &spec);
        let mut devices = spec.stages.iter().map(|s| match &s.kind {
            pipeline::StageKind::GpioEdge { channel, .. } => split_channel(*channel).0,
            pipeline::StageKind::Decoder { decoder_id, .. } | pipeline::StageKind::PwmDutyShift { decoder_id, .. } => self.decoder_device(*decoder_id),
        });
        let first = devices.next();
        report.across_devices = devices.any(|d| Some(d) != first);
        report
    }

    /// Decoder results in the samples of the device they come from.
    fn own_decoder_data(&self, device: usize) -> Vec<(u32, String, Vec<String>, Vec<Vec<Annotation>>)> {
        let decs = self.decoders.lock();
        let mut list: Vec<_> = decs
            .iter()
            .filter(|(&id, _)| Self::device_of(&decs, id) == device)
            .map(|(&id, d)| (id, d.source.kind_name().to_string(), d.source.row_names(), d.rows.clone()))
            .collect();
        drop(decs);
        list.sort_by_key(|x| x.0);
        list.into_iter().map(|(id, name, rnames, rows)| (id, name, rnames, rows.read().clone())).collect()
    }

    pub fn find_anomalies(&self, channel_names: &[String], glitch_max_samples: u64, limit: usize) -> Vec<Anomaly> {
        let t = self.timeline();
        let mut out = Vec::new();
        for (device, p) in t.parts.iter().enumerate() {
            let decs: Vec<_> = self.own_decoder_data(device).into_iter().map(|(id, name, _, rows)| (id, name, rows)).collect();
            let glitch = match glitch_max_samples {
                0 => 0,
                n => ((n as f64 / p.at.step).round() as u64).max(1),
            };
            let mut one = analyze::find_anomalies(&p.snap, &decs, &device_names(channel_names, device, p), glitch, limit);
            p.at.place_spans(one.iter_mut().map(|a| (&mut a.start, &mut a.end)));
            if t.parts.len() > 1 {
                for a in &mut one {
                    a.source = format!("{} · {}", p.name, a.source);
                    a.channel = a.channel.map(|c| timeline::join_channel(device, c));
                }
            }
            out.extend(one);
        }
        out.sort_by_key(|a| a.start);
        out.truncate(limit);
        out
    }

    pub fn diagnostic_report(&self, channel_names: &[String]) -> String {
        let t = self.timeline();
        let gf = self.glitch_filter_samples.load(Ordering::Relaxed);
        if t.parts.len() == 1 {
            return analyze::diagnostic_report(&t.parts[0].snap, channel_names, &self.own_decoder_data(0), gf);
        }
        let st = self.status();
        let mut md = format!("{}Times are on the common time axis, counted from the trigger if there is one.\n", analyze::REPORT_TITLE);
        for ((device, p), d) in t.parts.iter().enumerate().zip(&st.devices) {
            let place = match (d.clock, d.aligned) {
                (true, _) => "sets the time axis".into(),
                (_, true) => format!("lined up by hand: offset {:.6} ms, clock {:+.1} ppm", d.offset / t.samplerate.max(1) as f64 * 1e3, d.ppm),
                _ => "placed by when its samples arrived, which can be off by milliseconds".to_string(),
            };
            let gf = if gf == 0 { 0 } else { (gf as f64 / p.at.step).round() as u64 };
            let body = analyze::report_body(&p.snap, &device_names(channel_names, device, p), &self.own_decoder_data(device), gf, p.at.local(t.trigger.unwrap_or(0) as f64));
            let body = body.replace("\n### ", "\n#### ").replace("\n## ", "\n### ");
            md.push_str(&format!("\n## {}\n\n- **Time:** {place}\n{body}", p.name));
        }
        md
    }

    pub fn export_annotations(&self, decoder_id: Option<u32>, format: &str, path: &std::path::Path) -> Result<usize, String> {
        let t = self.timeline();
        let decs: Vec<(String, Vec<String>, Vec<Vec<Annotation>>)> = self
            .snapshot_decoder_data(decoder_id)
            .into_iter()
            .map(|(_, name, rnames, rows)| (name, rnames, rows))
            .collect();
        match format {
            "json" => crate::formats::export_annotations_json(&decs, t.samplerate, t.trigger, path),
            _ => crate::formats::export_annotations_csv(&decs, t.samplerate, t.trigger, path),
        }
    }

    // ---- decoders ----

    pub fn add_decoder(&self, config: DecoderConfig) -> u32 {
        let id = self.next_decoder.fetch_add(1, Ordering::Relaxed) as u32;
        let rows = config.rows().len();
        self.decoders.lock().insert(
            id,
            Decoder {
                source: DecoderSource::Native(config),
                device: 0,
                rows: Arc::new(RwLock::new(vec![Vec::new(); rows])),
                frames: Arc::new(RwLock::new(Vec::new())),
                cancel: Arc::new(AtomicBool::new(false)),
                busy: Arc::new(AtomicBool::new(false)),
            },
        );
        id
    }

    pub fn update_decoder(&self, id: u32, config: DecoderConfig) {
        if let Some(d) = self.decoders.lock().get_mut(&id) {
            d.source = DecoderSource::Native(config);
        }
    }

    /// Register a decoder whose annotations are produced out-of-process (e.g. a
    /// sidecar protocol decoder host) and stored in `Engine` for uniform rendering,
    /// searching, and CSV/JSON export without linking external decoder code here.
    pub fn add_external_decoder(&self, kind: String, name: String, row_names: Vec<String>) -> u32 {
        let id = self.next_decoder.fetch_add(1, Ordering::Relaxed) as u32;
        let rows = row_names.len().max(1);
        self.decoders.lock().insert(
            id,
            Decoder {
                source: DecoderSource::External { kind, name, row_names },
                device: 0,
                rows: Arc::new(RwLock::new(vec![Vec::new(); rows])),
                frames: Arc::new(RwLock::new(Vec::new())),
                cancel: Arc::new(AtomicBool::new(false)),
                busy: Arc::new(AtomicBool::new(false)),
            },
        );
        id
    }

    pub fn update_external_decoder(&self, id: u32, name: String, row_names: Vec<String>) {
        if let Some(d) = self.decoders.lock().get_mut(&id) {
            let row_count = row_names.len().max(1);
            if let DecoderSource::External { name: ref mut n, row_names: ref mut rn, .. } = d.source {
                *n = name;
                *rn = row_names;
            }
            let mut rows = d.rows.write();
            if rows.len() != row_count {
                *rows = vec![Vec::new(); row_count];
            }
        }
    }

    /// Tell which device's samples an external decoder reads; its results are placed accordingly.
    pub fn set_external_decoder_device(&self, id: u32, device: usize) {
        if let Some(d) = self.decoders.lock().get_mut(&id) {
            d.device = device;
        }
    }

    /// Device a decoder reads, following stacked decoders down to the one with channels.
    pub fn decoder_device(&self, id: u32) -> usize {
        Self::device_of(&self.decoders.lock(), id)
    }

    fn device_of(decs: &HashMap<u32, Decoder>, mut id: u32) -> usize {
        // Bounded, as a broken configuration could name itself as its parent.
        for _ in 0..=decs.len() {
            let Some(d) = decs.get(&id) else { return 0 };
            let Some(cfg) = d.source.native() else { return d.device };
            match cfg.parent_id() {
                Some(parent) if cfg.is_stacked() => id = parent,
                _ => return diff::on_device(cfg).ok().flatten().map_or(0, |(device, _)| device),
            }
        }
        0
    }

    /// Where a decoder's results belong on the time axis.
    fn decoder_placement(&self, id: u32) -> Placement {
        let device = self.decoder_device(id);
        self.timeline().part(device).map_or(Placement::IDENTITY, |p| p.at)
    }

    fn decoder_rate(&self, id: u32) -> u64 {
        self.device_snapshot(self.decoder_device(id)).meta.samplerate
    }

    pub fn set_external_decoder_busy(&self, id: u32, busy: bool) {
        if let Some(d) = self.decoders.lock().get(&id) {
            d.busy.store(busy, Ordering::Relaxed);
        }
    }

    pub fn set_external_annotations(&self, id: u32, mut new_rows: Vec<Vec<Annotation>>) {
        let decs = self.decoders.lock();
        let Some(d) = decs.get(&id) else { return };
        let expected = d.source.row_names().len().max(1);
        if new_rows.len() < expected {
            new_rows.resize_with(expected, Vec::new);
        }
        for (ri, r) in new_rows.iter_mut().enumerate() {
            for a in r.iter_mut() {
                a.row = ri as u8;
                if a.end < a.start {
                    a.end = a.start;
                }
            }
            r.sort_by_key(|a| (a.start, a.end));
        }
        let (rows, busy, gen) = (d.rows.clone(), d.busy.clone(), self.decode_gen.clone());
        drop(decs);
        *rows.write() = new_rows;
        busy.store(false, Ordering::Release);
        gen.fetch_add(1, Ordering::Release);
    }

    /// Store structured `OUTPUT_PYTHON`-style protocol frames produced by an
    /// out-of-process decoder so downstream stacked decoders can consume them.
    pub fn set_external_frames(&self, id: u32, frames: Vec<ProtocolFrame>) {
        let decs = self.decoders.lock();
        let Some(d) = decs.get(&id) else { return };
        let dst = d.frames.clone();
        drop(decs);
        *dst.write() = frames;
    }

    /// Return whether a single decoder instance currently has an active decode in flight.
    pub fn decoder_busy(&self, id: u32) -> bool {
        self.decoders
            .lock()
            .get(&id)
            .map_or(false, |d| d.busy.load(Ordering::Acquire))
    }

    /// Retrieve structured protocol frames emitted by a native or external parent decoder.
    ///
    /// Positions are the device's own sample numbers, as further decoding needs them.
    pub fn decoder_frames(&self, id: u32) -> DecoderFrames {
        let snap = self.device_snapshot(self.decoder_device(id));
        let capture_id = self.capture_id.load(Ordering::Relaxed);
        let (frames_arc, busy) = match self.decoders.lock().get(&id) {
            Some(d) => (Some(d.frames.clone()), d.busy.load(Ordering::Acquire)),
            None => (None, false),
        };
        let frames = frames_arc.map_or_else(Vec::new, |f| f.read().clone());
        DecoderFrames {
            capture_id,
            samplerate: snap.meta.samplerate,
            total_samples: snap.len,
            busy,
            frames,
        }
    }

    /// Extract edge-change transitions on `channel_mask` via the mipmap summary tree
    /// for efficient out-of-process decoding.
    ///
    /// Reads one device with its own channel and sample numbers; `on_axis` gives positions on the time axis instead.
    pub fn extract_transitions(&self, channel_mask: u64, max_transitions: usize, device: usize, on_axis: bool) -> TransitionStream {
        let mut stream = self.device_transitions(channel_mask, max_transitions, device);
        if on_axis {
            let t = self.timeline();
            if let Some(p) = t.part(device) {
                stream.transitions.iter_mut().for_each(|tr| tr.0 = p.at.to_axis(tr.0));
                stream.samplerate = t.samplerate;
                stream.total_samples = t.len();
            }
        }
        stream
    }

    fn device_transitions(&self, channel_mask: u64, max_transitions: usize, device: usize) -> TransitionStream {
        let snap = self.device_snapshot(device);
        let capture_id = self.capture_id.load(Ordering::Relaxed);
        if snap.len == 0 {
            return TransitionStream {
                capture_id,
                samplerate: snap.meta.samplerate,
                total_samples: 0,
                channels: snap.meta.channels,
                initial_value: 0,
                truncated: false,
                transitions: Vec::new(),
            };
        }
        let initial_value = snap.get(0) & channel_mask;
        let mut transitions = Vec::new();
        let mut truncated = false;
        if channel_mask != 0 && max_transitions > 0 {
            let mut pos = 0u64;
            while let Some(next) = snap.next_change(channel_mask, pos) {
                if transitions.len() >= max_transitions {
                    truncated = true;
                    break;
                }
                transitions.push((next, snap.get(next) & channel_mask));
                pos = next;
            }
        }
        TransitionStream {
            capture_id,
            samplerate: snap.meta.samplerate,
            total_samples: snap.len,
            channels: snap.meta.channels,
            initial_value,
            truncated,
            transitions,
        }
    }

    pub fn remove_decoder(&self, id: u32) {
        if let Some(d) = self.decoders.lock().remove(&id) {
            d.cancel.store(true, Ordering::Relaxed);
            d.busy.store(false, Ordering::Relaxed);
        }
    }

    /// Re-run a native decoder on the current capture (in the background on native targets,
    /// synchronously on `wasm32`). Stacked native decoders automatically wait for their parent's
    /// structured `ProtocolFrame`s (on non-wasm32) and store both visual annotations and emitted
    /// frames for downstream multi-level stacking.
    pub fn decode(&self, id: u32) {
        let snap = self.device_snapshot(self.decoder_device(id));
        let mut decs = self.decoders.lock();
        let (config, rows, frames, busy, cancel) = {
            let Some(d) = decs.get_mut(&id) else { return };
            // The decoder sees only its device, whose channels it knows by their own numbers.
            let Some(config) = d.source.native().and_then(|c| match diff::on_device(c) {
                Ok(Some((_, own))) => Some(own),
                Ok(None) => Some(c.clone()),
                Err(_) => None,
            }) else {
                return;
            };
            d.cancel.store(true, Ordering::Relaxed);
            let cancel = Arc::new(AtomicBool::new(false));
            d.cancel = cancel.clone();
            d.busy.store(true, Ordering::Release);
            (
                config,
                d.rows.clone(),
                d.frames.clone(),
                d.busy.clone(),
                cancel,
            )
        };
        let stacked_parent = if config.is_stacked() {
            config
                .parent_id()
                .filter(|&pid| pid != id)
                .and_then(|pid| decs.get(&pid).map(|p| (p.frames.clone(), p.busy.clone())))
        } else {
            None
        };
        drop(decs);
        let gen = self.decode_gen.clone();
        let run_decode = move || {
            let (result, new_frames) = if config.is_stacked() {
                if let Some((parent_frames_arc, parent_busy_arc)) = stacked_parent {
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                        while parent_busy_arc.load(Ordering::Acquire) {
                            if cancel.load(Ordering::Relaxed) {
                                return;
                            }
                            if std::time::Instant::now() >= deadline {
                                break;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                    }
                    #[cfg(target_arch = "wasm32")]
                    let _ = parent_busy_arc;
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let parent_frames = parent_frames_arc.read().clone();
                    config.decode_stacked(snap.meta.samplerate, snap.len, &parent_frames, &cancel)
                } else {
                    config.decode_stacked(snap.meta.samplerate, snap.len, &[], &cancel)
                }
            } else {
                config.decode_with_frames(&snap, &cancel)
            };
            if !cancel.load(Ordering::Relaxed) {
                *rows.write() = result;
                *frames.write() = new_frames;
                busy.store(false, Ordering::Release);
                gen.fetch_add(1, Ordering::Release);
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        std::thread::spawn(run_decode);
        #[cfg(target_arch = "wasm32")]
        run_decode();
    }

    pub fn annotations(&self, id: u32, row: usize, start: u64, end: u64, min_w: f64, limit: usize) -> Vec<Annotation> {
        let rows = match self.decoders.lock().get(&id) {
            Some(d) => d.rows.clone(),
            None => return vec![],
        };
        let rows = rows.read();
        let at = self.decoder_placement(id);
        let Some(r) = rows.get(row) else { return vec![] };
        if at.is_identity() {
            return decoders::query(r, start, end, min_w, limit);
        }
        let own = |pos: u64| at.sample_at(pos).unwrap_or(0);
        at.place(decoders::query(r, own(start), own(end).saturating_add(1), min_w / at.step, limit))
    }

    /// Page through all annotations of a row, for the data table.
    pub fn annotation_page(&self, id: u32, row: usize, offset: usize, limit: usize) -> (usize, Vec<Annotation>) {
        let rows = match self.decoders.lock().get(&id) {
            Some(d) => d.rows.clone(),
            None => return (0, vec![]),
        };
        let rows = rows.read();
        let Some(r) = rows.get(row) else { return (0, vec![]) };
        let end = (offset + limit).min(r.len());
        (r.len(), self.decoder_placement(id).place(r[offset.min(end)..end].to_vec()))
    }

    /// Filtered & searched page through a row's annotations, preserving original indices.
    pub fn annotation_page_filtered(
        &self,
        id: u32,
        row: usize,
        offset: usize,
        limit: usize,
        query: &str,
        class_filter: &str,
    ) -> FilteredPage {
        let rows = match self.decoders.lock().get(&id) {
            Some(d) => d.rows.clone(),
            None => return FilteredPage { total: 0, total_all: 0, items: vec![] },
        };
        let rows = rows.read();
        let Some(r) = rows.get(row) else {
            return FilteredPage { total: 0, total_all: 0, items: vec![] };
        };
        let mut page = decoders::search_page(r, offset, limit, query, class_filter);
        self.decoder_placement(id).place_spans(page.items.iter_mut().map(|a| (&mut a.start, &mut a.end)));
        page
    }

    /// Reconstruct timestamped console/terminal lines from a decoder row.
    pub fn annotation_terminal(&self, id: u32, row: usize, max_lines: usize) -> Vec<TerminalLine> {
        let rate = self.decoder_rate(id);
        let rows = match self.decoders.lock().get(&id) {
            Some(d) => d.rows.clone(),
            None => return vec![],
        };
        let rows = rows.read();
        let Some(r) = rows.get(row) else { return vec![] };
        let mut lines = decoders::terminal_lines(r, rate, max_lines);
        self.decoder_placement(id).place_spans(lines.iter_mut().map(|l| (&mut l.start, &mut l.end)));
        lines
    }

    /// Index of the first annotation in `row` ending at or after `sample`.
    pub fn annotation_index(&self, id: u32, row: usize, sample: u64) -> usize {
        let rows = match self.decoders.lock().get(&id) {
            Some(d) => d.rows.clone(),
            None => return 0,
        };
        let rows = rows.read();
        let sample = self.decoder_placement(id).sample_at(sample).unwrap_or(0);
        rows.get(row).map_or(0, |r| r.partition_point(|a| a.end < sample))
    }

    /// Page and filter a decoder's segmented packets according to `rule`.
    pub fn segment_page(
        &self,
        id: u32,
        rule: &SegmentRuleMode,
        offset: usize,
        limit: usize,
        query: &str,
    ) -> SegmentPage {
        let rate = self.decoder_rate(id);
        let (config, rows_arc) = match self.decoders.lock().get(&id) {
            Some(d) => match &d.source {
                DecoderSource::Native(cfg) => (cfg.clone(), d.rows.clone()),
                DecoderSource::External { .. } => {
                    return SegmentPage { total: 0, total_all: 0, items: vec![] }
                }
            },
            None => return SegmentPage { total: 0, total_all: 0, items: vec![] },
        };
        let rows = rows_arc.read();
        let segs = bursts::segment_decoder(id, &config, &rows, rate, rule);
        let mut page = bursts::segment_page(&segs, offset, limit, query);
        self.decoder_placement(id).place_spans(page.items.iter_mut().map(|s| (&mut s.start, &mut s.end)));
        page
    }

    /// Return detailed fields and hex/ASCII metadata for a single 1-based segment index.
    pub fn segment_detail(
        &self,
        id: u32,
        rule: &SegmentRuleMode,
        index: usize,
    ) -> Option<SegmentDetail> {
        let rate = self.decoder_rate(id);
        let (config, rows_arc) = match self.decoders.lock().get(&id) {
            Some(d) => match &d.source {
                DecoderSource::Native(cfg) => (cfg.clone(), d.rows.clone()),
                DecoderSource::External { .. } => return None,
            },
            None => return None,
        };
        let rows = rows_arc.read();
        let segs = bursts::segment_decoder(id, &config, &rows, rate, rule);
        let mut detail = bursts::segment_detail(&segs, index, &config, &rows)?;
        let at = self.decoder_placement(id);
        at.place_spans(detail.fields.iter_mut().map(|f| (&mut f.start, &mut f.end)));
        at.place_spans([(&mut detail.segment.start, &mut detail.segment.end)].into_iter());
        Some(detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait_done(e: &Engine, timeout: Duration) -> Status {
        let t0 = Instant::now();
        loop {
            let st = e.status();
            if matches!(st.state, AcqState::Done | AcqState::Error) || t0.elapsed() > timeout {
                return st;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn pretrigger_time_defaults_to_100_ms() {
        let opts: StartOptions = serde_json::from_str(r#"{"deviceId":"demo","samplerate":1000000}"#).unwrap();
        assert_eq!((opts.pretrigger, opts.pretrigger_time), (0.1, 0.1));
        let opts: StartOptions = serde_json::from_str(r#"{"deviceId":"demo","samplerate":1000000,"pretriggerTime":0.25}"#).unwrap();
        assert_eq!(opts.pretrigger_time, 0.25);
    }

    #[test]
    fn until_stopped_keeps_the_pretrigger_time() {
        let e = Engine::new();
        // D5 high as D6 rises first happens 16 ms into the demo's loop, so a 10 ms ring is full.
        let trigger = serde_json::from_str(r#"[{"channel":5,"condition":"high"},{"channel":6,"condition":"rising"}]"#).unwrap();
        let opts = StartOptions {
            device_id: devices::demo::ID.into(),
            samplerate: 4_000_000,
            sample_limit: 0,
            trigger,
            pulse_trigger: None,
            pretrigger: 0.5,
            pretrigger_time: 0.01,
            voltage_threshold: None,
            analog: None,
            digital: None,
            repeat: false,
            devices: vec![],
        };
        e.start(opts).unwrap();
        let t0 = Instant::now();
        while e.status().trigger.is_none() && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        e.stop();
        let st = e.status();
        assert_eq!((st.trigger, st.pretrigger_kept), (Some(40_000), None), "{}", st.message);
    }

    fn demo_opts(sample_limit: u64) -> StartOptions {
        StartOptions {
            device_id: devices::demo::ID.into(),
            samplerate: 1_000_000,
            sample_limit,
            trigger: vec![],
            pulse_trigger: None,
            pretrigger: 0.1,
            pretrigger_time: 0.1,
            voltage_threshold: None,
            analog: None,
            digital: None,
            repeat: false,
            devices: vec![],
        }
    }

    #[test]
    fn clear_after_a_finished_capture() {
        let e = Engine::new();
        e.start(demo_opts(100_000)).unwrap();
        let done = wait_done(&e, Duration::from_secs(5));
        assert_eq!((done.state, done.samples), (AcqState::Done, 100_000), "{}", done.message);
        e.clear();
        let st = e.status();
        assert_eq!((st.state, st.message.as_str(), st.samples), (AcqState::Idle, "", 0));
        assert!(st.capture_id > done.capture_id);
        assert_eq!((st.samplerate, st.channels), (done.samplerate, done.channels));
    }

    #[test]
    fn clear_after_an_error() {
        let e = Engine::new();
        e.start(demo_opts(100_000)).unwrap();
        wait_done(&e, Duration::from_secs(5));
        {
            let mut st = e.status.lock();
            st.state = AcqState::Error;
            st.message = "USB transfer failed".into();
        }
        e.clear();
        let st = e.status();
        assert_eq!((st.state, st.message.as_str(), st.samples), (AcqState::Idle, "", 0));
    }

    #[test]
    fn clear_is_ignored_while_capturing() {
        let e = Engine::new();
        e.start(demo_opts(0)).unwrap();
        let t0 = Instant::now();
        while e.status().samples == 0 && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let before = e.status();
        e.clear();
        let after = e.status();
        assert_eq!((after.state, after.capture_id), (AcqState::Running, before.capture_id));
        assert!(after.samples >= before.samples && after.samples > 0);
        e.stop();
    }

    #[test]
    fn missing_sigrok_cli_leaves_the_list_unchanged() {
        let e = Engine::new();
        e.set_sigrok_path(Some("/nonexistent/sigrok-cli".into()));
        let before: Vec<String> = e.list_devices().into_iter().map(|d| d.id).collect();
        let after: Vec<String> = e.rescan_devices().into_iter().map(|d| d.id).collect();
        assert_eq!(before, after);
        assert_eq!(after[after.len() - 3..], [devices::demo::ID, devices::demo::SECOND_ID, devices::demo_scope::ID]);
        let st = e.sigrok_status();
        assert!(!st.found);
        assert_eq!(st.download.as_deref(), Some(sigrok::DOWNLOAD_PAGE));
    }

    #[cfg(unix)]
    #[test]
    fn listing_reuses_the_scan_without_running_sigrok_cli() {
        let log = std::env::temp_dir().join(format!("edgewise-sigrok-calls-{}", std::process::id()));
        let _ = std::fs::remove_file(&log);
        let bin = sigrok::tests::stub::script(
            "engine",
            &format!(
                r#"echo "$*" >> '{}'
case "$*" in
  -V) echo 'sigrok-cli 0.7.2' ;;
  -L) echo 'Supported hardware drivers:'; echo '  ols  OLS'; echo '  fx2lafw  FX2' ;;
  "-d ols --scan") echo "ols:conn=/dev/ttyACM0 - Openbench Logic Sniffer v1.01 with 2 channels: 0 1" ;;
  *--show*) echo "    samplerate (10 Hz - 100 MHz in steps of 1 Hz)" ;;
  *) exit 1 ;;
esac"#,
                log.display()
            ),
        );
        let calls = || std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        let e = Engine::new();
        e.set_sigrok_path(Some(bin.clone()));
        let list = e.rescan_devices();
        let ran = calls();
        assert!(ran >= 4, "sigrok-cli calls: {ran}");
        assert!(std::fs::read_to_string(&log).unwrap().contains("-d fx2lafw --scan"), "fx2lafw scanned too");
        let ids: Vec<String> = list.iter().map(|d| d.id.clone()).collect();
        let n = ids.len();
        assert_eq!(ids[n - 4..], ["sigrok:ols:/dev/ttyACM0", devices::demo::ID, devices::demo::SECOND_ID, devices::demo_scope::ID]);
        assert!(ids[..n - 4].iter().all(|i| ["fx2:", "saleae:", "mso9200:"].iter().any(|p| i.starts_with(p))));
        assert_eq!(list[n - 3].default_samplerate, 20_000_000);

        for _ in 0..3 {
            let again: Vec<String> = e.list_devices().into_iter().map(|d| d.id).collect();
            assert!(again.contains(&"sigrok:ols:/dev/ttyACM0".to_string()));
        }
        assert_eq!(calls(), ran, "list_devices ran sigrok-cli");
        let st = e.sigrok_status();
        assert_eq!((st.found, st.version.as_deref(), st.path), (true, Some("0.7.2"), Some(bin.display().to_string())));
        let _ = std::fs::remove_file(&log);
    }

    /// With a real `sigrok-cli` on PATH (CI installs one); skipped otherwise.
    fn real_demo() -> Option<Engine> {
        let cands = sigrok::candidates(std::env::var_os("PATH").as_deref());
        let Some(cli) = sigrok::locate(None, &cands, &sigrok::TIMEOUTS) else {
            eprintln!("sigrok-cli not installed; skipping");
            return None;
        };
        save_real_output(&cli.path);
        let e = Engine::new();
        e.rescan_with(Some("demo"), &sigrok::TIMEOUTS);
        Some(e)
    }

    /// Keeps the raw output next to the UI screenshots, so CI uploads it for fixtures.
    fn save_real_output(bin: &std::path::Path) {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui-checks/sigrok-output");
        let _ = std::fs::create_dir_all(&dir);
        for (name, args) in [
            ("version", &["-V"][..]),
            ("drivers", &["-L"]),
            ("scan-demo", &["-d", "demo", "--scan"]),
            ("show-demo", &["-d", "demo", "--show"]),
        ] {
            let out = sigrok::run(bin, args, Duration::from_secs(10)).unwrap_or_default();
            let _ = std::fs::write(dir.join(format!("{name}.txt")), out);
        }
    }

    #[test]
    fn real_sigrok_demo_is_listed_with_8_channels() {
        let Some(e) = real_demo() else { return };
        let list = e.list_devices();
        let dev = list.iter().find(|d| d.id == "sigrok:demo").unwrap_or_else(|| panic!("{list:?}"));
        assert_eq!(dev.channels, 8);
        assert_eq!(dev.driver, "sigrok");
        assert!(dev.note.as_deref().unwrap_or("").starts_with("via sigrok-cli "), "{:?}", dev.note);
        assert!(dev.samplerates.contains(&1_000_000), "{:?}", dev.samplerates);
    }

    #[test]
    fn real_sigrok_demo_timed_capture() {
        let Some(e) = real_demo() else { return };
        let opts = StartOptions {
            device_id: "sigrok:demo".into(),
            samplerate: 1_000_000,
            sample_limit: 100_000,
            trigger: vec![],
            pulse_trigger: None,
            pretrigger: 0.1,
            pretrigger_time: 0.1,
            voltage_threshold: None,
            analog: None,
            digital: None,
            repeat: false,
            devices: vec![],
        };
        e.start(opts).unwrap();
        let st = wait_done(&e, Duration::from_secs(15));
        assert_eq!((st.state, st.message.as_str(), st.samples), (AcqState::Done, "", 100_000));
    }

    #[test]
    fn real_sigrok_demo_triggered_capture() {
        let Some(e) = real_demo() else { return };
        let trigger = serde_json::from_str(r#"[{"channel":0,"condition":"rising"}]"#).unwrap();
        let opts = StartOptions {
            device_id: "sigrok:demo".into(),
            samplerate: 1_000_000,
            sample_limit: 100_000,
            trigger,
            pulse_trigger: None,
            pretrigger: 0.1,
            pretrigger_time: 0.1,
            voltage_threshold: None,
            analog: None,
            digital: None,
            repeat: false,
            devices: vec![],
        };
        e.start(opts).unwrap();
        let st = wait_done(&e, Duration::from_secs(15));
        assert_eq!((st.state, st.samples), (AcqState::Done, 100_000), "{}", st.message);
        // The demo's D0 toggles within the first few samples, so the pre-trigger
        // buffer holds only what came before that first rising edge.
        let t = st.trigger.expect("trigger recorded");
        assert!(t > 0 && t <= 10_000, "trigger at {t}");
        let s = e.snapshot();
        assert_eq!((s.get(t - 1) & 1, s.get(t) & 1), (0, 1), "rising edge on D0 at {t}");
    }

    #[test]
    fn real_sigrok_demo_stop() {
        let Some(e) = real_demo() else { return };
        let opts = StartOptions {
            device_id: "sigrok:demo".into(),
            samplerate: 1_000_000,
            sample_limit: 0,
            trigger: vec![],
            pulse_trigger: None,
            pretrigger: 0.1,
            pretrigger_time: 0.1,
            voltage_threshold: None,
            analog: None,
            digital: None,
            repeat: false,
            devices: vec![],
        };
        e.start(opts).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        let t0 = Instant::now();
        e.stop();
        assert!(t0.elapsed() < Duration::from_millis(1500), "{:?}", t0.elapsed());
        let st = e.status();
        assert_eq!(st.state, AcqState::Done, "{}", st.message);
        assert!(st.samples > 0);
    }

    #[test]
    fn load_with_session_restores_trigger_and_glitch_filter() {
        let e = Engine::new();
        let cap = Capture::new(10_000_000, 4);
        // Pattern with a 1-sample glitch at sample 10 and wide pulse from 50..80.
        let mut data = vec![0u8; 200];
        data[10] = 0b0001;
        data[50..80].fill(0b0001);
        cap.append(&data);
        cap.set_trigger(Some(50));

        let names = vec!["TX".into(), "RX".into(), "SCL".into(), "SDA".into()];
        let mut session = EdgewiseSession::from_names(4, &names, Some(50));
        session.glitch_filter = 3;

        let path = std::env::temp_dir().join("edgewise-engine-session-test.sr");
        crate::formats::save_sr_with_session(&cap.snapshot(), &names, Some(&session), &path).unwrap();

        let loaded = e.load_with_session(&path).unwrap();
        assert_eq!(loaded.names, names);
        assert!(loaded.session.is_some());
        let st = e.status();
        assert_eq!(st.state, AcqState::Done);
        assert_eq!(st.trigger, Some(50));
        assert_eq!(st.glitch_filter, 3);
        // Glitch at sample 10 suppressed by restored glitch filter, wide pulse preserved.
        assert_eq!(e.snapshot().get(10) & 1, 0);
        assert_eq!(e.snapshot().get(60) & 1, 1);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn external_decoder_annotations_export_and_extract_transitions() {
        let e = Engine::new();
        let cap = Capture::new(10_000_000, 4);
        let mut data = vec![0u8; 100];
        data[10..30].fill(0b0001);
        data[30..50].fill(0b0011);
        data[50..80].fill(0b0100); // bit 2 only
        cap.append(&data);
        e.replace_capture(Arc::new(cap));

        // Extract transitions only on channels 0 & 1 (mask = 0b0011).
        let ts = e.extract_transitions(0b0011, 1000, 0, false);
        assert_eq!(ts.samplerate, 10_000_000);
        assert_eq!(ts.total_samples, 100);
        assert_eq!(ts.initial_value, 0);
        assert!(!ts.truncated);
        assert_eq!(ts.transitions, vec![(10, 0b0001), (30, 0b0011), (50, 0b0000)]);

        // Register external decoder and push annotations.
        let id = e.add_external_decoder("sigrok:i2c".into(), "I²C (sigrok)".into(), vec!["Address/Data".into(), "Warnings".into()]);
        e.set_external_decoder_busy(id, true);
        assert!(e.status().decoding);

        let gen_before = e.status().decode_gen;
        e.set_external_annotations(
            id,
            vec![
                vec![
                    Annotation { start: 30, end: 50, row: 0, class: decoders::class::DATA, text: "Data write: 42".into() },
                    Annotation { start: 10, end: 25, row: 0, class: decoders::class::ADDRESS, text: "Address write: 50".into() },
                ],
                vec![Annotation { start: 51, end: 55, row: 1, class: decoders::class::WARN, text: "NACK".into() }],
            ],
        );
        let st = e.status();
        assert!(!st.decoding);
        assert!(st.decode_gen > gen_before);

        // Annotations are sorted by start and queryable via range, filtered page, and CSV/JSON export.
        let q = e.annotations(id, 0, 0, 100, 0.0, 100);
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].text, "Address write: 50");
        assert_eq!(q[1].text, "Data write: 42");

        let page = e.annotation_page_filtered(id, 0, 0, 10, "42", "all");
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].index, 1);

        let csv_path = std::env::temp_dir().join("edgewise-external-dec.csv");
        let n = e.export_annotations(Some(id), "csv", &csv_path).unwrap();
        assert_eq!(n, 3);
        let csv = std::fs::read_to_string(&csv_path).unwrap();
        assert!(csv.contains("I²C (sigrok),Address/Data,address,Address write: 50"), "{csv}");
        assert!(csv.contains("I²C (sigrok),Warnings,warning,NACK"), "{csv}");
        let _ = std::fs::remove_file(&csv_path);

        e.remove_decoder(id);
        assert!(e.annotations(id, 0, 0, 100, 0.0, 100).is_empty());

        // Verify 64-channel high-bit transitions (channels 55 and 63, above JS Number safe integer width).
        let cap64 = Capture::new(10_000_000, 64);
        let bit55 = 1u64 << 55;
        let bit63 = 1u64 << 63;
        let mut words = vec![bit63; 60];
        for w in &mut words[10..25] {
            *w = bit63 | bit55;
        }
        for w in &mut words[25..40] {
            *w = bit55;
        }
        for w in &mut words[40..60] {
            *w = 0;
        }
        let raw_bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        cap64.append(&raw_bytes);
        e.replace_capture(Arc::new(cap64));
        let mask = bit55 | bit63;
        let ts64 = e.extract_transitions(mask, 1000, 0, false);
        assert_eq!(ts64.channels, 64);
        assert_eq!(ts64.initial_value, bit63);
        assert_eq!(
            ts64.transitions,
            vec![(10, bit63 | bit55), (25, bit55), (40, 0)]
        );
    }

    #[test]
    fn byte_loaders_round_trip_sr_vcd_reference_and_reject_malformed() {
        // 1. Round-trip an .sr archive via raw bytes.
        let e = Engine::new();
        let cap = Capture::new(1_000_000, 4);
        let samples = vec![0x00u8, 0x01, 0x03, 0x02, 0x00, 0x05, 0x07, 0x04];
        cap.append(&samples);
        e.replace_capture(Arc::new(cap));
        let names = vec!["TX".to_string(), "SCL".to_string(), "SDA".to_string(), "CS".to_string()];
        let sr_path = std::env::temp_dir().join(format!("edgewise-byte-loader-{}.sr", std::process::id()));
        crate::formats::save_sr(&e.snapshot(), &names, &sr_path).unwrap();
        let sr_bytes = std::fs::read(&sr_path).unwrap();
        let _ = std::fs::remove_file(&sr_path);

        let e2 = Engine::new();
        let loaded_sr = e2.load_session_bytes(&sr_bytes, "capture.sr").unwrap();
        assert_eq!(loaded_sr.names, names);
        assert!(loaded_sr.sim.is_none());
        assert_eq!(e2.status().samples, samples.len() as u64);
        assert_eq!(e2.status().samplerate, 1_000_000);

        // 2. Inspect and load VCD simulation from bytes.
        let vcd = b"$timescale 1ns $end\n\
$scope module top $end\n\
$var wire 1 ! clk $end\n\
$var wire 1 \" rst $end\n\
$upscope $end\n\
$enddefinitions $end\n\
#0\n0!\n1\"\n\
#10\n1!\n\
#20\n0!\n0\"\n\
#30\n1!\n";
        let info = e2.inspect_sim_bytes(vcd, "tb.vcd").unwrap();
        assert_eq!(info.format, "vcd");
        assert_eq!(info.total_signals, 2);

        let loaded_vcd = e2.load_sim_bytes(vcd, "tb.vcd", None).unwrap();
        assert_eq!(loaded_vcd.names, vec!["clk", "rst"]);
        assert!(loaded_vcd.sim.is_some());
        assert!(e2.status().samples > 0);

        // load_session_bytes also auto-dispatches simulation filenames.
        let loaded_vcd2 = e2.load_session_bytes(vcd, "tb.vcd").unwrap();
        assert_eq!(loaded_vcd2.names, vec!["clk", "rst"]);
        assert!(loaded_vcd2.sim.is_some());

        // 3. Load reference from .sr, .vcd, and .csv bytes.
        let ref_sr = e2.load_reference_bytes(&sr_bytes, "golden.sr", None).unwrap();
        assert_eq!(ref_sr.channels, names);
        let ref_vcd = e2.load_reference_bytes(vcd, "golden.vcd", None).unwrap();
        assert_eq!(ref_vcd.channels, vec!["clk", "rst"]);
        let csv = b"Time [s],uart_tx,spi_cs\n0,1,1\n0.000001,0,0\n0.000002,1,1\n";
        let loaded_csv = e2.load_session_bytes(csv, "saleae.csv").unwrap();
        assert_eq!(loaded_csv.names, vec!["uart_tx", "spi_cs"]);
        assert!(loaded_csv.sim.is_none());
        let ref_csv = e2.load_reference_bytes(csv, "golden.csv", None).unwrap();
        assert_eq!(ref_csv.channels, vec!["uart_tx", "spi_cs"]);

        // 4. Malformed bytes return clean errors instead of panicking.
        assert!(e2.load_session_bytes(b"not a valid zip", "bad.sr").is_err());
        assert!(e2.load_session_bytes(b"", "bad.csv").is_err());
        assert!(e2.inspect_sim_bytes(b"not a valid vcd", "bad.vcd").is_err());
        assert!(e2.load_sim_bytes(b"not a valid fst", "bad.fst", None).is_err());
        assert!(e2.load_reference_bytes(b"garbage", "bad.sr", None).is_err());
    }

    #[test]
    fn native_stacked_decoder_two_and_three_level_cascade_and_samplerate_override() {
        use crate::decoders::{Format, I2cConfig, TestStackedConfig};

        let e = Engine::new();
        // Build an I2C write of 0x42 to 7-bit address 0x50 on SCL=D0, SDA=D1.
        let mut samples = Vec::new();
        let push = |buf: &mut Vec<u8>, scl: u8, sda: u8, n: usize| {
            buf.extend(std::iter::repeat(scl | (sda << 1)).take(n));
        };
        let write_byte = |buf: &mut Vec<u8>, byte: u8| {
            for b in (0..8).rev() {
                let bit = (byte >> b) & 1;
                buf.extend(std::iter::repeat(bit << 1).take(4));
                buf.extend(std::iter::repeat(1 | (bit << 1)).take(4));
                buf.extend(std::iter::repeat(bit << 1).take(2));
            }
            buf.extend(std::iter::repeat(0u8).take(4));
            buf.extend(std::iter::repeat(1u8).take(4));
            buf.extend(std::iter::repeat(0u8).take(2));
        };
        push(&mut samples, 1, 1, 10);
        push(&mut samples, 1, 0, 5);
        push(&mut samples, 0, 0, 5);
        write_byte(&mut samples, (0x50 << 1) | 0);
        write_byte(&mut samples, 0x42);
        push(&mut samples, 0, 0, 4);
        push(&mut samples, 1, 0, 4);
        push(&mut samples, 1, 1, 10);

        let cap = Capture::new(1_000_000, 2);
        cap.append(&samples);
        e.replace_capture(Arc::new(cap));

        // 3-level native stack: I2C -> L1 (filter DATA WRITE) -> L2 (consume L1 frames)
        let id_i2c = e.add_decoder(DecoderConfig::I2c(I2cConfig { scl: 0, sda: 1, format: Format::Hex }));
        let id_l1 = e.add_decoder(DecoderConfig::TestStacked(TestStackedConfig {
            parent_id: Some(id_i2c),
            input_protocol: "i2c".into(),
            output_protocol: Some("test_mid".into()),
            tag_prefix: "L1".into(),
            filter_tag: Some("DATA WRITE".into()),
        }));
        let id_l2 = e.add_decoder(DecoderConfig::TestStacked(TestStackedConfig {
            parent_id: Some(id_l1),
            input_protocol: "test_mid".into(),
            output_protocol: None,
            tag_prefix: "L2".into(),
            filter_tag: None,
        }));
        let id_orphan = e.add_decoder(DecoderConfig::TestStacked(TestStackedConfig {
            parent_id: Some(9999),
            input_protocol: "i2c".into(),
            output_protocol: None,
            tag_prefix: "ORPHAN".into(),
            filter_tag: None,
        }));

        // Launch all levels back-to-back without sleeping in between; Engine::decode waits on parent busy.
        e.decode(id_i2c);
        e.decode(id_l1);
        e.decode(id_l2);
        e.decode(id_orphan);

        let t0 = Instant::now();
        while e.status().decoding && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!e.status().decoding, "decoders finished within timeout");

        let l1_anns = e.annotations(id_l1, 0, 0, 10_000, 0.0, 100);
        assert_eq!(l1_anns.len(), 1, "L1 filtered exactly one DATA WRITE: {l1_anns:?}");
        assert_eq!(l1_anns[0].text, "L1:DATA WRITE:66");

        let l1_frames = e.decoder_frames(id_l1);
        assert_eq!(l1_frames.samplerate, 1_000_000);
        assert_eq!(l1_frames.frames.len(), 1);
        assert_eq!(l1_frames.frames[0].data, serde_json::json!(["L1", 66, 1_000_000]));

        let l2_anns = e.annotations(id_l2, 0, 0, 10_000, 0.0, 100);
        assert_eq!(l2_anns.len(), 1, "L2 consumed L1 emitted frame: {l2_anns:?}");
        assert_eq!(l2_anns[0].text, "L2:L1:66");

        // Orphan stacked decoder completes cleanly with 0 annotations.
        assert!(e.annotations(id_orphan, 0, 0, 10_000, 0.0, 100).is_empty());

        // Override sample rate and verify capture_id increments and re-decode sees new rate.
        let cap_before = e.status().capture_id;
        e.set_samplerate(4_000_000);
        assert_eq!(e.status().samplerate, 4_000_000);
        assert!(e.status().capture_id > cap_before);
        e.decode(id_i2c);
        e.decode(id_l1);
        let t1 = Instant::now();
        while e.status().decoding && t1.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let l1_after = e.decoder_frames(id_l1);
        assert_eq!(l1_after.samplerate, 4_000_000);
        assert_eq!(l1_after.frames[0].data, serde_json::json!(["L1", 66, 4_000_000]));
    }

    #[test]
    fn usb_three_level_native_cascade_in_engine() {
        use crate::decoders::usb_signalling::test_helpers::UsbWaveBuilder;
        use crate::decoders::{Format, UsbPacketConfig, UsbRequestConfig, UsbSignallingConfig};

        let mut w = UsbWaveBuilder::new(1, 0, false, 100_000_000);
        // SOF 1136 + IN ADDR 2 EP 1 + DATA0 [00 01 00 00] + ACK
        w.push_token(0x5, 1136);
        w.push_token(0x9, (1 << 7) | 2);
        w.push_data(0x3, &[0x00, 0x01, 0x00, 0x00]);
        w.push_handshake(0x2);

        let e = Engine::new();
        let cap = Capture::new(w.samplerate, 8);
        cap.append(&w.samples);
        e.replace_capture(Arc::new(cap));

        let id_sig = e.add_decoder(DecoderConfig::UsbSignalling(UsbSignallingConfig {
            dp: 1,
            dm: 0,
            signalling: "auto".into(),
        }));
        let id_pkt = e.add_decoder(DecoderConfig::UsbPacket(UsbPacketConfig {
            parent_id: Some(id_sig),
            format: Format::Hex,
        }));
        let id_req = e.add_decoder(DecoderConfig::UsbRequest(UsbRequestConfig {
            parent_id: Some(id_pkt),
        }));

        // Trigger all 3 levels concurrently; Engine::decode waits on each parent's busy flag.
        e.decode(id_sig);
        e.decode(id_pkt);
        e.decode(id_req);

        let t0 = Instant::now();
        while e.status().decoding && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!e.status().decoding, "3-level USB cascade finished within timeout");

        let len = w.samples.len() as u64;
        let pkts = e.annotations(id_pkt, 0, 0, len, 0.0, 100);
        let pkt_texts: Vec<&str> = pkts.iter().map(|a| a.text.as_str()).collect();
        assert_eq!(
            pkt_texts,
            vec!["SOF 1136", "IN ADDR 2 EP 1", "DATA0 [ 00 01 00 00 ]", "ACK"]
        );

        let reqs = e.annotations(id_req, 0, 0, len, 0.0, 100);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].text, "BULK in: [ 00 01 00 00 ] : ACK");
    }

    #[test]
    fn load_sr_bytes_with_rate_tracks_missing_samplerate_and_overrides() {
        use std::io::Write;
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("version", opts).unwrap();
            zip.write_all(b"2").unwrap();
            zip.start_file("metadata", opts).unwrap();
            zip.write_all(b"[global]\nsigrok version=0.5.2\n\n[device 1]\ncapturefile=logic-1\ntotal probes=2\nprobe1=SCL\nprobe2=SDA\nunitsize=1\n").unwrap();
            zip.start_file("logic-1-1", opts).unwrap();
            zip.write_all(&[0x03u8, 0x01, 0x00, 0x03]).unwrap();
            zip.finish().unwrap();
        }
        let sr_bytes = cursor.into_inner();

        let e = Engine::new();
        let loaded = e.load_session_bytes(&sr_bytes, "no-rate.sr").unwrap();
        assert_eq!(loaded.has_samplerate, Some(false));
        assert_eq!(loaded.names, vec!["SCL", "SDA"]);
        assert_eq!(e.status().samplerate, 1_000_000);

        e.set_samplerate(16_000_000);
        assert_eq!(e.status().samplerate, 16_000_000);

        let loaded_override = e
            .load_session_bytes_with_rate(&sr_bytes, "no-rate.sr", Some(4_000_000))
            .unwrap();
        assert_eq!(loaded_override.has_samplerate, Some(false));
        assert_eq!(e.status().samplerate, 4_000_000);
    }

    // ---- several devices ----

    fn device(id: &str, name: &str, samplerate: u64, seconds: f64) -> DeviceStart {
        DeviceStart {
            device_id: id.into(),
            name: name.into(),
            samplerate,
            sample_limit: (seconds * samplerate as f64) as u64,
            trigger: vec![],
            pulse_trigger: None,
            voltage_threshold: None,
            analog: None,
            digital: None,
            ppm: 0.0,
        }
    }

    fn together(devices: Vec<DeviceStart>) -> StartOptions {
        StartOptions { devices, ..demo_opts(0) }
    }

    fn scope_start(name: &str, seconds: f64, level: Option<f64>) -> DeviceStart {
        let trigger = level.map(|level| devices::AnalogTrigger { channel: 1, rising: true, level });
        let analog = devices::AnalogSettings { channels: vec![0, 1], samplerate: 0, trigger, scope: vec![] };
        DeviceStart { analog: Some(analog), ..device(devices::demo_scope::ID, name, 5_000_000, seconds) }
    }

    fn until(e: &Engine, f: impl Fn(&Status) -> bool) -> Status {
        let t = Instant::now();
        loop {
            let st = e.status();
            if f(&st) {
                return st;
            }
            assert!(t.elapsed().as_secs() < 10, "{st:?}");
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    fn alone(d: DeviceStart, repeat: bool) -> StartOptions {
        StartOptions { device_id: d.device_id, samplerate: d.samplerate, sample_limit: d.sample_limit, analog: d.analog, repeat, ..demo_opts(0) }
    }

    #[test]
    fn devices_kept_open_are_released_once() {
        static RELEASED: AtomicU64 = AtomicU64::new(0);
        fn release() {
            RELEASED.fetch_add(1, Ordering::Relaxed);
        }
        devices::on_shutdown(release);
        devices::on_shutdown(release);
        let e = Engine::new();
        e.start(demo_opts(0)).unwrap();
        e.shutdown();
        assert_eq!((e.status().state, RELEASED.load(Ordering::Relaxed)), (AcqState::Done, 1));
        e.shutdown();
        assert_eq!(RELEASED.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_driver_can_tell_something_about_the_capture() {
        let e = Engine::new();
        let narrow = |name: &str| {
            let mut d = scope_start(name, 0.01, None);
            let c = devices::ScopeChannel { range_mv: 200, coupling: Default::default(), probe: 1.0 };
            d.analog.as_mut().unwrap().scope = vec![c; 2];
            d
        };
        e.start(alone(narrow(""), false)).unwrap();
        assert!(wait_done(&e, Duration::from_secs(5)).notice.unwrap().starts_with("A0 and A1 go beyond their range"));
        e.start(together(vec![device(devices::demo::ID, "Demo", 4_000_000, 0.02), narrow("Scope")])).unwrap();
        assert!(wait_done(&e, Duration::from_secs(5)).notice.unwrap().starts_with("Scope: A0 and A1"));
        e.start(alone(scope_start("", 0.01, None), false)).unwrap();
        assert_eq!(wait_done(&e, Duration::from_secs(5)).notice, None);
    }

    #[test]
    fn a_device_with_its_own_trigger_records_one_block() {
        let e = Engine::new();
        e.start(alone(scope_start("", 0.001, Some(2.4)), false)).unwrap();
        let st = wait_done(&e, Duration::from_secs(5));
        assert_eq!((st.state, st.samples, st.trigger, st.frames), (AcqState::Done, 5_000, Some(500), 0), "{}", st.message);
        assert!(e.analog_value_at(1, 499).unwrap() < 2.4 && e.analog_value_at(1, 500).unwrap() >= 2.4);
        // A level that never comes is waited for until stopped.
        e.start(alone(scope_start("", 0.001, Some(4.0)), false)).unwrap();
        until(&e, |s| s.state == AcqState::Waiting);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(e.status().state, AcqState::Waiting);
        e.stop();
        assert_eq!((e.status().state, e.status().samples), (AcqState::Done, 0));
        // What the device can't do is refused before the last capture is replaced.
        let id = e.status().capture_id;
        assert!(e.start(alone(scope_start("", 1.0, None), false)).unwrap_err().contains("up to 500000"));
        assert!(e.start(StartOptions { repeat: true, ..demo_opts(1000) }).unwrap_err().contains("can't repeat"));
        assert_eq!(e.status().capture_id, id);
    }

    #[test]
    fn a_repeating_run_replaces_whole_captures_and_takes_new_settings() {
        let e = Engine::new();
        let with = |seconds, level| alone(scope_start("", seconds, level), true);
        e.start(with(0.001, Some(2.4))).unwrap();
        let first = until(&e, |s| s.frames >= 1);
        let third = until(&e, |s| s.frames >= 3);
        assert!(third.capture_id > first.capture_id);
        assert_eq!((third.state, third.samples, third.trigger), (AcqState::Running, 5_000, Some(500)));
        // Refused settings leave the run as it was.
        e.update(with(1.0, Some(2.4)));
        let st = until(&e, |s| s.rejected.is_some());
        assert!(st.rejected.unwrap().contains("up to 500000"));
        until(&e, |s| s.frames >= st.frames + 2 && s.samples == 5_000);
        e.update(StartOptions { samplerate: 1_000_000, ..with(0.0, Some(2.4)) });
        e.update(StartOptions { samplerate: 1_000_000, sample_limit: 2_000, ..with(0.0, Some(2.4)) });
        let st = until(&e, |s| s.samples == 2_000);
        assert_eq!((st.samplerate, st.rejected, st.trigger), (1_000_000, None, Some(200)));
        // No trigger for a while: shown as waiting, with the last capture still there.
        e.update(StartOptions { samplerate: 1_000_000, sample_limit: 2_000, ..with(0.0, Some(4.0)) });
        assert_eq!(until(&e, |s| s.state == AcqState::Waiting).samples, 2_000);
        e.stop();
        assert_eq!((e.status().state, e.status().samples), (AcqState::Done, 2_000));
        e.start(demo_opts(1000)).unwrap();
        assert_eq!(wait_done(&e, Duration::from_secs(5)).frames, 0);
    }

    #[test]
    fn a_device_with_its_own_trigger_records_with_others() {
        let e = Engine::new();
        let demo = |trigger| DeviceStart { trigger, ..device(devices::demo::ID, "Demo", 20_000_000, 0.1) };
        let rising = |channel| vec![TriggerTerm { channel, condition: crate::trigger::Condition::Rising }];
        // Its own trigger starts the other device too.
        e.start(together(vec![demo(vec![]), scope_start("Scope", 0.01, Some(2.4))])).unwrap();
        let st = wait_done(&e, Duration::from_secs(10));
        assert_eq!(st.state, AcqState::Done, "{}", st.message);
        let at = st.trigger.unwrap();
        let v = |back: u64| e.analog_value_at(17, at - back).unwrap();
        assert!(v(8) < 2.4 && v(0) >= 2.4, "{} {}", v(8), v(0));
        assert_eq!((st.devices[0].samples, st.devices[1].samples), (2_000_000, 50_000));
        assert!((at as i64 - 200_000).abs() < 400_000, "{at}");
        assert!(st.devices[1].start > 0.0 && st.devices[1].start < 2_000_000.0);
        // The other one's trigger starts it, also while it waits for its own.
        for level in [None, Some(4.0)] {
            e.start(together(vec![demo(rising(7)), scope_start("Scope", 0.01, level)])).unwrap();
            let st = wait_done(&e, Duration::from_secs(10));
            assert_eq!((st.state, st.devices[1].samples), (AcqState::Done, 50_000), "{}", st.message);
            let late = st.devices[1].start - st.trigger.unwrap() as f64;
            assert!((-20_000.0..1_000_000.0).contains(&late), "{late} samples after the trigger");
        }
        let all = StartOptions { repeat: true, ..together(vec![demo(vec![]), scope_start("Scope", 0.01, None)]) };
        assert!(e.start(all).unwrap_err().contains("single device"));
    }

    #[test]
    fn only_the_chosen_channels_are_recorded() {
        let e = Engine::new();
        let first = DeviceStart { digital: Some(vec![0, 7]), ..device("demo", "One", 20_000_000, 0.02) };
        let second = DeviceStart { digital: Some(vec![]), samplerate: 100_000, sample_limit: 2_000, analog: Some(devices::AnalogSettings { channels: vec![1], samplerate: 100_000, trigger: None, scope: vec![] }), ..device("demo-2", "Two", 5_000_000, 0.02) };
        e.start(together(vec![first, second])).unwrap();
        let st = wait_done(&e, Duration::from_secs(10));
        assert_eq!(st.recorded, Some(vec![0, 7]));
        assert_eq!(e.channel_stats(0, u64::MAX).iter().map(|s| s.channel).collect::<Vec<_>>(), [0, 7]);
        assert_eq!((st.devices[1].samplerate, st.analog_channels.last().unwrap().step), (100_000, 1.0));
        assert_eq!((e.timeline().level(1, 100), e.timeline().level(64, 100)), (None, None));
        assert!(e.timeline().level(0, 100).is_some());

        // The filter keeps the choice, and a capture of everything says nothing.
        e.set_glitch_filter(4);
        assert_eq!(e.status().recorded, Some(vec![0, 7]));
        e.start(together(vec![device("demo", "One", 20_000_000, 0.01), device("demo-2", "Two", 5_000_000, 0.01)])).unwrap();
        assert_eq!(wait_done(&e, Duration::from_secs(10)).recorded, None);
    }

    #[test]
    fn an_analog_level_starts_every_device() {
        // The sine of the second device rises through 2.4 V.
        let level = devices::AnalogTrigger { channel: 1, rising: true, level: 2.4 };
        for (rate, slack) in [(0, 0.01), (100_000, 0.06)] {
            let e = Engine::new();
            let analog = Some(devices::AnalogSettings { channels: vec![0, 1], samplerate: rate, trigger: Some(level), scope: vec![] });
            let second = DeviceStart { analog, ..device("demo-2", "Two", 5_000_000, 0.02) };
            e.start(together(vec![device("demo", "One", 20_000_000, 0.02), second])).unwrap();
            let st = wait_done(&e, Duration::from_secs(10));
            assert_eq!(st.state, AcqState::Done, "{}", st.message);
            assert!(st.devices.iter().all(|d| d.samples as f64 / d.samplerate as f64 > 0.0199), "{:?}", st.devices);
            let at = st.trigger.unwrap();
            let (now, later) = (e.analog_value_at(17, at).unwrap(), e.analog_value_at(17, at + st.samplerate / 10_000).unwrap());
            assert!((now - 2.4).abs() < slack && later > now, "{now} then {later} V");
        }
        let e = Engine::new();
        let both = |channels, trigger: Vec<TriggerTerm>| {
            let analog = Some(devices::AnalogSettings { channels, samplerate: 0, trigger: Some(level), scope: vec![] });
            e.start(together(vec![DeviceStart { analog, trigger, ..device("demo", "One", 20_000_000, 0.01) }, device("demo-2", "Two", 5_000_000, 0.01)])).unwrap_err()
        };
        assert!(both(vec![1], vec![TriggerTerm { channel: 0, condition: crate::trigger::Condition::Rising }]).contains("not on both"));
        assert!(both(vec![0], vec![]).contains("A1, which isn't being recorded"));
    }

    #[test]
    fn triggers_need_a_recorded_channel() {
        let e = Engine::new();
        let start = |d: DeviceStart| e.start(together(vec![d, device("demo-2", "Two", 5_000_000, 0.01)])).unwrap_err();
        let on = |channel| vec![TriggerTerm { channel, condition: crate::trigger::Condition::Rising }];
        let base = DeviceStart { digital: Some(vec![0, 7]), ..device("demo", "One", 20_000_000, 0.01) };
        assert_eq!(start(DeviceStart { trigger: on(3), ..base.clone() }), "One: The trigger uses D3, which isn't being recorded");
        let none = start(DeviceStart { digital: Some(vec![]), analog: Some(devices::AnalogSettings { channels: vec![], samplerate: 0, trigger: None, scope: vec![] }), ..base });
        assert_eq!(none, "One: No channels are switched on");
    }

    #[test]
    fn analog_at_its_own_rate_is_measured_and_read_by_time() {
        let analog = |samplerate| Some(devices::AnalogSettings { channels: vec![1], samplerate, trigger: None, scope: vec![] });
        let e = Engine::new();
        let first = DeviceStart { analog: analog(12_500_000), ..device("demo", "One", 20_000_000, 0.02) };
        let second = DeviceStart { analog: analog(100_000), ..device("demo-2", "Two", 5_000_000, 0.02) };
        e.start(StartOptions { devices: vec![first, second], ..serde_json::from_str(r#"{"deviceId":"","samplerate":1}"#).unwrap() }).unwrap();
        wait_done(&e, Duration::from_secs(10));
        let st = e.status();
        assert_eq!(st.analog_channels.iter().map(|a| (a.index, a.step)).collect::<Vec<_>>(), [(0, 1.6), (16, 50.0)]);
        for s in e.analog_stats(0, u64::MAX) {
            assert!((s.freq_hz.unwrap() - 500.0).abs() < 1.0, "{s:?}");
            assert!((s.mean.unwrap() - 1.65).abs() < 0.2, "{s:?}");
        }
        // The value read next to each sample is the one stored for that moment.
        for (d, a) in st.analog_channels.iter().enumerate() {
            let p = e.timeline().parts[d].clone();
            for i in [0u64, 7, 200] {
                let own = (a.offset + i as f64 * a.step).ceil() as u64;
                assert_eq!(e.analog_value_at(a.index, p.at.to_axis(own)), p.snap.analog.samples(0, i, 1).first().copied());
            }
        }
    }

    #[test]
    fn two_devices_keep_their_own_rates_on_one_axis() {
        let e = Engine::new();
        // The faster device sets the axis although it comes second.
        let mut slow = device(devices::demo::SECOND_ID, "Slow", 2_000_000, 0.2);
        slow.ppm = 50.0;
        e.start(together(vec![slow, device(devices::demo::ID, "Fast", 20_000_000, 0.2)])).unwrap();
        let st = wait_done(&e, Duration::from_secs(10));
        assert_eq!((st.state, st.message.as_str(), st.notice.clone()), (AcqState::Done, "", None));
        assert_eq!(st.samplerate, 20_000_000);
        let d = &st.devices;
        assert_eq!((d[0].samples, d[1].samples), (400_000, 4_000_000));
        assert_eq!((d[0].clock, d[1].clock, d[0].aligned, d[1].aligned), (false, true, false, true));
        assert_eq!((d[1].offset, d[1].step, d[1].start), (0.0, 1.0, st.lead as f64));
        assert!((d[0].step - 10.0 * 1.00005).abs() < 1e-9 && d[0].start >= 0.0);
        assert!(d[0].offset.abs() < 0.1 * 20e6, "started {} samples apart", d[0].offset);
        assert!(st.samples >= 4_000_000);
        let analog: Vec<usize> = st.analog_channels.iter().map(|a| a.index).collect();
        assert_eq!(analog, [0, 1, 16, 17]);
        // Both see the same 10 kHz PWM on D7.
        let t = e.timeline();
        let period = |ch: u8, from: u64| {
            let rise = |mut p| loop {
                p = t.next_change(ch, p).unwrap();
                if t.level(ch, p) == Some(true) {
                    break p;
                }
            };
            let a = rise(from);
            rise(a) - a
        };
        assert!(period(7, st.lead + 1000).abs_diff(2000) <= 10 && period(71, st.lead + 500_000).abs_diff(2000) <= 10);
        e.clear();
        let st = e.status();
        assert_eq!((st.state, st.samples, st.devices.len()), (AcqState::Idle, 0, 2));
        // One device again: no trace of the others.
        e.start(demo_opts(1000)).unwrap();
        let st = wait_done(&e, Duration::from_secs(5));
        assert_eq!((st.samples, st.devices.len(), st.lead), (1000, 0, 0));
    }

    #[test]
    fn a_failing_device_leaves_the_others_running() {
        let e = Engine::new();
        e.start(together(vec![device(devices::demo::ID, "Main", 4_000_000, 0.8), device(devices::demo::FAILING_ID, "Bad", 1_000_000, 0.8)])).unwrap();
        let st = wait_done(&e, Duration::from_secs(10));
        assert_eq!((st.state, st.message.as_str()), (AcqState::Done, ""));
        assert_eq!(st.notice.as_deref(), Some("Bad: The demo device was unplugged"));
        assert_eq!((st.devices[0].samples, st.devices[1].state.clone()), (3_200_000, AcqState::Error));
        assert!(st.devices[1].samples > 100_000 && st.devices[1].samples < 400_000, "{}", st.devices[1].samples);
    }

    #[test]
    fn a_short_memory_ends_early() {
        let e = Engine::new();
        e.start(together(vec![device(devices::demo::ID, "Main", 4_000_000, 0.4), device(devices::demo::SHORT_ID, "Short", 1_000_000, 0.4)])).unwrap();
        let st = wait_done(&e, Duration::from_secs(10));
        assert_eq!((st.state, st.notice), (AcqState::Done, None));
        assert_eq!((st.devices[0].samples, st.devices[1].samples), (1_600_000, 50_000));
        // It fills its memory from the moment the others start, within a few blocks.
        assert!(st.devices[1].offset.abs() < 0.1 * 4e6, "{}", st.devices[1].offset);
    }

    #[test]
    fn stopping_ends_every_device() {
        let e = Engine::new();
        e.start(together(vec![device(devices::demo::ID, "A", 4_000_000, 0.0), device(devices::demo::SECOND_ID, "B", 4_000_000, 0.0)])).unwrap();
        let t0 = Instant::now();
        while e.status().devices.iter().any(|d| d.samples == 0) && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(e.status().state, AcqState::Running);
        e.stop();
        let st = e.status();
        assert!(st.devices.iter().all(|d| d.state == AcqState::Done && d.samples > 0));
        // Equally fast: the first one is the clock.
        assert!(st.devices[0].clock);
    }

    #[test]
    fn unusable_sets_are_refused_and_keep_the_last_capture() {
        let e = Engine::new();
        e.start(demo_opts(1000)).unwrap();
        wait_done(&e, Duration::from_secs(5));
        let demo = |name: &str| device(devices::demo::ID, name, 4_000_000, 0.1);
        let refuse = |v: Vec<DeviceStart>| e.start(together(v)).unwrap_err();
        assert_eq!(refuse(vec![demo("A"), demo("B")]), "B is selected twice");
        assert_eq!(refuse(vec![demo("A"); 5]), "At most 4 devices can record together");
        assert!(refuse(vec![demo("A"), device("nope", "B", 1, 0.1)]).starts_with("B: Unknown device"));
        assert_eq!(e.status().samples, 1000);
    }

    #[test]
    fn a_trigger_on_one_device_starts_all() {
        let e = Engine::new();
        // D5 rises every 20 ms.
        for hunter in 0..2 {
            let mut devs = vec![device(devices::demo::ID, "Main", 4_000_000, 0.1), device(devices::demo::SECOND_ID, "Second", 1_000_000, 0.1)];
            devs[hunter].trigger = vec![TriggerTerm { channel: 5, condition: crate::trigger::Condition::Rising }];
            e.start(StartOptions { pretrigger: 0.02, ..together(devs) }).unwrap();
            let st = wait_done(&e, Duration::from_secs(10));
            assert_eq!((st.state, st.notice.clone()), (AcqState::Done, None));
            assert_eq!((st.devices[0].samples, st.devices[1].samples), (400_000, 100_000));
            // The trigger lies on the rising edge of the device that fired.
            let (t, ch) = (e.timeline(), (hunter * 64 + 5) as u8);
            let at = st.trigger.unwrap();
            assert_eq!((t.level(ch, at), t.level(ch, at - 4)), (Some(true), Some(false)));
            let d = &st.devices[hunter];
            assert!(at as f64 - d.start <= 0.02 * d.samples as f64 * d.step + 4.0);
            assert_eq!(t.parts.iter().filter(|p| p.snap.meta.trigger.is_some()).count(), 1);
            assert!(st.devices[1].offset.abs() < 0.03 * 4e6, "{}", st.devices[1].offset);
            assert_eq!(e.timeline().parts[1 - hunter].snap.analog.channel_len(0), st.devices[1 - hunter].samples);
        }
    }

    #[test]
    fn a_silent_device_is_left_out() {
        let stops: Vec<Arc<Control>> = vec![Arc::default(), Arc::default()];
        let g = Group::new(vec![true, true], vec![false, false], stops.clone());
        assert!(!g.admit(0) && !g.admit(0));
        g.pretend_waiting();
        assert!(!g.admit(0), "the block that ends the wait is dropped");
        assert!(g.admit(0) && !g.admit(1));
        assert!(!stops[0].stop.load(Ordering::Relaxed) && stops[1].stop.load(Ordering::Relaxed));
    }

    #[test]
    fn decoders_run_on_their_own_device_and_land_on_the_axis() {
        use crate::decoders::{UartConfig, UartConfig as U};
        let e = Engine::new();
        e.start(together(vec![device(devices::demo::ID, "Fast", 20_000_000, 0.1), device(devices::demo::SECOND_ID, "Slow", 4_000_000, 0.1)])).unwrap();
        wait_done(&e, Duration::from_secs(10));
        let uart = |channel| DecoderConfig::Uart(UartConfig { channel, ..U::default() });
        let ids = [0, 64].map(|ch| e.add_decoder(uart(ch)));
        for id in ids {
            e.decode(id);
        }
        let t0 = Instant::now();
        while ids.iter().any(|&id| e.decoder_busy(id)) && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ids.map(|id| e.decoder_device(id)), [0, 1]);
        let t = e.timeline();
        for (id, ch) in ids.into_iter().zip([0u8, 64]) {
            let (total, items) = e.annotation_page(id, 0, 0, 1000);
            assert!(total > 20, "{total} on {ch}");
            // Each byte starts on a falling edge of its own channel, give or take one of its samples.
            for a in items.iter().skip(1).filter(|a| a.end - a.start > 1000) {
                let edge = t.prev_change(ch, a.start + 6).unwrap();
                assert!(a.start.abs_diff(edge) <= 6, "{} vs {edge} on {ch}", a.start);
                let m = e.measure(ch, a.start + 6).unwrap();
                assert_eq!((m.high, m.start), (false, edge));
            }
            let mid = &items[10];
            let found = e.annotations(id, 0, mid.start, mid.end, 0.0, 10);
            assert!(found.iter().any(|a| (a.start, a.end) == (mid.start, mid.end)));
            assert!(e.annotation_index(id, 0, mid.start + 10) == 10);
        }
        let stats = e.channel_stats(0, u64::MAX);
        assert_eq!((stats.len(), stats[8].channel, stats[15].channel), (16, 64, 71));
        assert_eq!(e.analog_stats(0, u64::MAX).iter().map(|s| s.channel).collect::<Vec<_>>(), [0, 1, 16, 17]);
        let mixed = DecoderConfig::I2c(crate::decoders::I2cConfig { scl: 1, sda: 66, ..Default::default() });
        assert!(diff::on_device(&mixed).is_err());
    }

    #[test]
    fn matching_edges_recovers_offset_and_drift() {
        let e = Engine::new();
        e.start(together(vec![device(devices::demo::ID, "Fast", 20_000_000, 0.5), device(devices::demo::SECOND_ID, "Slow", 5_000_000, 0.5)])).unwrap();
        assert!(e.set_device_offset(1, 0.0).unwrap_err().contains("ended"));
        wait_done(&e, Duration::from_secs(10));
        assert!(e.set_device_offset(0, 5.0).unwrap_err().contains("time axis"));
        let slow = || e.status().devices[1].clone();
        assert_eq!((slow().aligned, slow().matched), (false, 0));

        // The same event on both: rising edges of D5 that end a long low phase, counted from a rough position.
        let long_low = |ch: u8, from: u64| {
            let t = e.timeline();
            let mut p = from;
            loop {
                let a = t.next_change(ch, p).unwrap();
                let b = t.next_change(ch, a).unwrap();
                // D5 stays high for 4 ms once per 20 ms loop of the demo.
                if t.level(ch, a) == Some(true) && b - a > 60_000 {
                    return a;
                }
                p = a;
            }
        };
        e.set_device_offset(1, 0.0).unwrap();
        assert_eq!(slow().offset, 0.0);
        let gen = e.status().decode_gen;
        let near = |from: u64| (long_low(64 + 5, from), long_low(5, from));
        let (own, other) = near(400_000);
        e.match_edges(69, own, 5, other, false).unwrap();
        assert!(e.status().decode_gen > gen);
        let first = slow();
        assert_eq!((first.aligned, first.matched, first.ppm), (true, 1, 0.0));
        let t = e.timeline();
        // It lies next to the other edge now.
        let moved = t.next_change(69, other - 20).unwrap();
        assert!(e.match_edges(69, moved, 7, other, true).unwrap_err().contains("at least 4.0 ms"));
        assert!(e.match_edges(69, moved, 70, other, false).unwrap_err().contains("different"));
        let (own2, other2) = near(e.status().lead + 8_000_000);
        // Loops of 20 ms: an edge one loop off isn't the same event.
        assert!(e.match_edges(69, own2, 5, long_low(5, other2), true).unwrap_err().contains("clock error"));
        assert_eq!(slow(), first);
        e.match_edges(69, own2, 5, other2, true).unwrap();
        let both = slow();
        assert_eq!(both.matched, 2);
        assert!((both.ppm - devices::demo::SECOND_PPM).abs() < 1.5, "{} ppm", both.ppm);
        // Everything in between lines up to within a sample of the slower device and one of the faster.
        for i in 1..20 {
            let (a, b) = near(e.status().lead + 400_000 * i);
            assert!(a.abs_diff(b) <= 6, "{a} {b}");
        }

        e.set_device_offset(1, both.offset + 40.0).unwrap();
        assert!((slow().offset - both.offset - 40.0).abs() < 1e-6 && slow().ppm == both.ppm);
        e.reset_device_alignment(1).unwrap();
        assert_eq!((slow().aligned, slow().matched, slow().ppm), (false, 0, 0.0));
    }

    /// Two devices that see the same signals: 20 MHz, and 5 MHz 50 ppm slow with its start 3 ms later.
    fn two_views() -> Engine {
        let e = Engine::new();
        e.start(together(vec![device(devices::demo::ID, "Fast", 20_000_000, 0.15), device(devices::demo::SECOND_ID, "Slow", 5_000_000, 0.15)])).unwrap();
        wait_done(&e, Duration::from_secs(10));
        // D5 goes high for 4 ms once per 20 ms.
        let t = e.timeline();
        let pulses = |ch: u8| {
            let (mut p, mut v) = (0, vec![]);
            while let Some(a) = t.next_change(ch, p) {
                if t.level(ch, a) == Some(true) && t.next_change(ch, a).is_some_and(|b| b - a > 60_000) {
                    v.push(a);
                }
                p = a;
            }
            v
        };
        let (a, b) = (pulses(5), pulses(69));
        // In the first device's own samples, as lining up can move the start of the axis.
        let a1 = a[1] - t.parts[0].at.offset as u64;
        e.match_edges(69, b[1], 5, a[1], false).unwrap();
        e.parts.lock()[1].ppm = devices::demo::SECOND_PPM;
        let lined = e.status().devices[1].offset;
        // Turning the clock moves everything but the first sample; match again.
        let t = e.timeline();
        let a1 = t.parts[0].at.to_axis(a1);
        let near = t.next_change(69, a1.saturating_sub(2_000)).unwrap();
        e.match_edges(69, near, 5, a1, false).unwrap();
        assert!((e.status().devices[1].offset - lined).abs() < 2_000.0);
        e
    }

    #[test]
    fn contracts_and_pipelines_measure_between_devices() {
        let e = two_views();
        let rule = |source_ch, target_ch, target_edge: &str| -> TimingContractRule {
            serde_json::from_value(serde_json::json!({
                "id": "r", "name": "r", "sourceCh": source_ch, "sourceEdge": "rising", "targetCh": target_ch, "targetEdge": target_edge, "search": "next"
            }))
            .unwrap()
        };
        // The duty cycle changes all the time, so all rules have to look at the same stretch.
        let (lo, hi) = e.timeline().common_range(&[7, 71]);
        // High time of the 10 kHz PWM on D7, seen as rising edge on one device and falling edge on the other.
        let res = e.evaluate_timing_contracts(vec![rule(7, 7, "falling"), rule(7, 71, "falling"), rule(71, 7, "falling"), rule(7, 72, "falling")], Some(lo), Some(hi));
        assert_eq!(res.iter().map(|r| r.across_devices).collect::<Vec<_>>(), [false, true, true, true]);
        assert_eq!((res[0].quantum_ns, res[1].quantum_ns), (50.0, 200.0));
        let own = res[0].median_ns.unwrap();
        for r in &res[1..3] {
            assert!(r.total_pairs > 1_000 && r.unpaired <= 2, "{} pairs, {} unpaired", r.total_pairs, r.unpaired);
            assert!((r.median_ns.unwrap() - own).abs() <= 500.0, "{} against {own}", r.median_ns.unwrap());
        }
        assert!(res[3].quantization_warning.as_ref().unwrap().contains("out of range"));

        let spec: PipelineSpec = serde_json::from_value(serde_json::json!({
            "id": "p", "name": "p", "matchPolicy": "strictFifo",
            "stages": [
                { "id": "a", "label": "a", "kind": { "kind": "gpioEdge", "channel": 5, "edge": "rising" }, "minDelayUs": 0, "maxDelayUs": 0 },
                { "id": "b", "label": "b", "kind": { "kind": "gpioEdge", "channel": 69, "edge": "falling" }, "minDelayUs": 0, "maxDelayUs": 5000 }
            ]
        }))
        .unwrap();
        let rep = e.trace_pipeline(spec);
        assert!(rep.across_devices && rep.complete_count >= 5, "{:?}", rep.warning);
        assert!(rep.traces.iter().any(|t| t.events.iter().any(|ev| ev.summary.starts_with("Slow D5"))));
    }

    #[test]
    fn detection_issues_and_the_report_cover_every_device() {
        let e = two_views();
        let mut names = vec![String::new(); 72];
        names[64] = "Console".into();
        let found = e.auto_detect_with_names(&names);
        assert_eq!(found.channels.len(), 16);
        let uarts: Vec<_> = found.protocols.iter().filter(|p| p.kind == "uart").collect();
        assert_eq!(uarts.iter().map(|p| p.channels.clone()).collect::<Vec<_>>(), [vec![0], vec![64]]);
        assert!(uarts[1].detail.starts_with("Slow · ") && matches!(&uarts[1].config, DecoderConfig::Uart(c) if c.channel == 64));
        let i2c = found.protocols.iter().filter(|p| p.kind == "i2c").nth(1).unwrap();
        assert!(matches!(&i2c.config, DecoderConfig::I2c(c) if (c.scl, c.sda) == (65, 66) || (c.scl, c.sda) == (66, 65)));

        let issues = e.find_anomalies(&names, 400, 10_000);
        assert!(issues.windows(2).all(|w| w[0].start <= w[1].start));
        let t = e.timeline();
        let slow = issues.iter().find(|a| a.channel == Some(64)).expect("short pulses on the second UART");
        assert!(slow.source == "Slow · Console" && t.change_at(64, slow.start).is_some());
        assert!(issues.iter().any(|a| a.channel == Some(0)));

        let md = e.diagnostic_report(&names);
        assert_eq!(md.matches("\n### Signal Summary").count(), 2);
        assert!(md.contains("\n## Fast\n\n- **Time:** sets the time axis") && md.contains("| D0 | Console |") && md.contains("lined up by hand"));
    }

    #[test]
    fn diff_compares_each_device_with_its_own() {
        let e = two_views();
        let names = vec![String::new(); 72];
        let sum = e.pin_reference(None, names.clone()).unwrap();
        assert_eq!((sum.channels.len(), sum.channels[8].as_str(), sum.samplerate), (16, "Slow · D0", 20_000_000));
        let rep = e.compute_diff(DiffAnchor::FirstEdge, None, 1.0, names.clone(), false).unwrap();
        assert_eq!((rep.matched_channels.len(), rep.total_divergences), (16, 0));
        assert_eq!((rep.matched_channels[8].cur_index, rep.matched_channels[8].ref_index), (64, 64));
        assert!(rep.channel_summaries.iter().any(|c| c.cur_channel == 71 && c.matched_edges > 1_000));

        // Moving a device moves its edges against the reference, and only its own.
        let off = e.status().devices[1].offset;
        e.set_device_offset(1, off + 200.0).unwrap();
        let marker = e.status().lead + 500_000;
        assert!(e.compute_diff(DiffAnchor::MarkerA, Some(marker), 1.0, names.clone(), false).unwrap_err().contains("Marker A"));
        e.set_device_offset(1, off).unwrap();
        e.pin_reference(Some(marker), names.clone()).unwrap();
        e.set_device_offset(1, off + 200.0).unwrap();
        let rep = e.compute_diff(DiffAnchor::MarkerA, Some(marker), 500.0, names.clone(), false).unwrap();
        assert!(rep.divergence_spans.iter().all(|s| s.channel >= 64) && rep.total_divergences > 100);
        let skew = rep.divergence_spans.iter().find_map(|s| s.skew_ns).unwrap();
        assert!((skew.abs() - 10_000.0).abs() < 100.0, "{skew}");
        // The ghost of the second device, in its own channel bits.
        let start = marker as f64 / 20e6;
        let ghost = e.reference_render(start, 1e-6, 200, DiffAnchor::MarkerA, Some(marker), names.clone(), 1).unwrap();
        assert!(ghost.chunks(2).any(|c| c[0] & 0x80 != 0) && ghost.chunks(2).any(|c| c[0] & 0x80 == 0));

        // A capture from one device against several: compared with the first.
        e.start(demo_opts(1_000_000)).unwrap();
        wait_done(&e, Duration::from_secs(5));
        let rep = e.compute_diff(DiffAnchor::FirstEdge, None, 1.0, vec![], false).unwrap();
        assert_eq!((rep.matched_channels.len(), rep.unmatched_ref_channels.len()), (8, 8));
    }

    struct TempFolder(PathBuf);
    impl TempFolder {
        fn new(name: &str) -> TempFolder {
            let dir = std::env::temp_dir().join(format!("edgewise-set-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            TempFolder(dir)
        }
    }
    impl Drop for TempFolder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_set_reopens_unchanged_without_a_missing_file_and_as_reference() {
        let dir = TempFolder::new("round");
        let index = dir.0.join("bench.ewset");
        let e = two_views();
        let before = e.status();
        let mut names = vec![String::new(); 72];
        (names[0], names[65]) = ("TX".into(), "SCL".into());
        let marker = before.lead + 1_000_000;
        let session: EdgewiseSession = serde_json::from_value(serde_json::json!({
            "channelOrder": [65, 0], "markers": { "a": marker, "b": null },
            "decoders": [{ "id": 1, "name": "u", "color": "#ffffff", "config": { "kind": "uart", "channel": 64 } }]
        }))
        .unwrap();
        let files = e.save_set(&index, &names, Some(session)).unwrap();
        let on_disk: Vec<_> = files.iter().map(|f| f.file_name().unwrap().to_str().unwrap()).collect();
        assert_eq!(on_disk, ["bench.ewset", "bench - Fast.sr", "bench - Slow.sr"]);
        let text = std::fs::read_to_string(&index).unwrap();
        assert!(!text.contains("demo") && !text.contains(dir.0.to_str().unwrap()), "{text}");

        let back = Engine::new();
        let loaded = back.load_with_session(&index).unwrap();
        assert_eq!((loaded.devices.clone(), loaded.notice), (vec![8, 8], None));
        assert_eq!((loaded.names[0].as_str(), loaded.names[9].as_str(), loaded.names[8].as_str()), ("TX", "SCL", "D0"));
        let s = loaded.session.unwrap();
        assert_eq!((s.channels.len(), &s.channel_order[..3], s.channels[9].index), (16, &[65, 0, 1][..], 65));
        assert_eq!((s.markers.a, s.decoders.len()), (Some(marker as f64), 1));
        let after = back.status();
        assert_eq!((after.samples, after.lead, after.samplerate, after.state), (before.samples, before.lead, before.samplerate, AcqState::Done));
        for (a, b) in after.devices.iter().zip(&before.devices) {
            assert_eq!((&a.name, a.samples, a.samplerate, a.ppm, a.aligned, a.matched), (&b.name, b.samples, b.samplerate, b.ppm, b.aligned, b.matched));
            assert!((a.offset - b.offset).abs() < 1e-6 && a.clock == b.clock);
        }
        let (t0, t1) = (e.timeline(), back.timeline());
        for ch in [0, 7, 64, 71] {
            let edges = |t: &Timeline| std::iter::successors(t.next_change(ch, 0), |&p| t.next_change(ch, p)).take(500).collect::<Vec<_>>();
            assert_eq!(edges(&t0), edges(&t1));
        }
        assert_eq!(back.analog_value_at(17, marker), e.analog_value_at(17, marker));
        // Taking back the alignment still leads to where the samples arrived.
        e.reset_device_alignment(1).unwrap();
        back.reset_device_alignment(1).unwrap();
        assert!((e.status().devices[1].offset - back.status().devices[1].offset).abs() < 1e-3);

        // As a reference for the same capture there is nothing to report.
        let sum = back.load_reference_file(&index).unwrap();
        assert_eq!((sum.channels.len(), sum.source_label.as_str(), sum.from_file), (16, "bench.ewset", true));
        back.load_with_session(&index).unwrap();
        let rep = back.compute_diff(DiffAnchor::FirstEdge, None, 1.0, names.clone(), false).unwrap();
        assert_eq!((rep.matched_channels.len(), rep.total_divergences), (16, 0));

        // Without the file of one device, the other keeps its channels and its place in time.
        std::fs::remove_file(&files[1]).unwrap();
        let loaded = back.load_with_session(&index).unwrap();
        assert!(loaded.notice.unwrap().contains("Fast: the file \"bench - Fast.sr\" is missing"));
        let st = back.status();
        assert_eq!((&st.state, st.devices[0].samples, st.devices[1].samples), (&AcqState::Done, 0, before.devices[1].samples));
        let at = loaded.session.unwrap().markers.a.unwrap();
        let slow = |st: &Status, pos: f64| (pos - st.devices[1].start) / st.devices[1].step;
        assert!((slow(&st, at) - slow(&before, marker as f64)).abs() < 1.0);

        std::fs::remove_file(&files[2]).unwrap();
        let err = back.load_with_session(&index).unwrap_err();
        assert!(err.contains("bench - Fast.sr") && err.contains("bench - Slow.sr"));
        assert_eq!(back.status().devices.len(), 2, "a set that can't be opened leaves the capture alone");
    }

    #[test]
    fn a_tampered_index_is_refused() {
        let dir = TempFolder::new("bad");
        let index = dir.0.join("x.ewset");
        let e = Engine::new();
        let open = |text: &str| {
            std::fs::write(&index, text).unwrap();
            e.load_with_session(&index).unwrap_err()
        };
        let dev = |file: &str| format!(r#"{{"name":"a","file":"{file}","samplerate":0,"channels":9999}}"#);
        assert!(open("{").contains("not a set"));
        assert!(open(r#"{"version":2,"devices":[]}"#).contains("newer version"));
        assert!(open(r#"{"version":1,"devices":[]}"#).contains("1 to 4"));
        assert!(open(&format!(r#"{{"version":1,"devices":[{}]}}"#, [dev("a.sr"), dev("a.sr"), dev("a.sr"), dev("a.sr"), dev("a.sr")].join(","))).contains("found 5"));
        assert!(open(&format!(r#"{{"version":1,"devices":[{}]}}"#, dev("../a.sr"))).contains("same folder"));
        assert!(open(&format!(r#"{{"version":1,"devices":[{}]}}"#, dev("a.sr"))).contains("missing"));
    }

    #[test]
    fn vcd_export_lines_up_all_devices() {
        let dir = TempFolder::new("vcd");
        let path = dir.0.join("both.vcd");
        let e = two_views();
        e.export_vcd(&path, &vec![String::new(); 72]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("$scope module Fast $end") && text.contains("$scope module Slow $end"));
        let times: Vec<u64> = text.lines().filter_map(|l| l.strip_prefix('#')?.parse().ok()).collect();
        assert!(times.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(*times.last().unwrap(), e.status().samples * 50_000);

        // Read back, the edges are where the time axis has them.
        let back = Engine::new();
        assert_eq!(back.load(&path).unwrap().len(), 16);
        let (t, b) = (e.timeline(), back.timeline());
        assert_eq!(b.samplerate, t.samplerate);
        for (ch, read) in [(5u8, 5u8), (69, 13)] {
            let edges = |t: &Timeline, ch: u8| {
                std::iter::successors(t.next_change(ch, 400_000), |&p| t.next_change(ch, p)).take_while(|&p| p < 2_800_000).collect::<Vec<_>>()
            };
            let found = edges(&t, ch);
            assert!(found.len() > 10);
            assert_eq!(edges(&b, read), found);
        }
    }
}
