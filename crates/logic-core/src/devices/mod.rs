//! Capture sources.

pub mod demo;
pub mod demo_scope;
#[cfg(feature = "hardware")]
pub mod fx2lafw;
#[cfg(feature = "hardware")]
pub mod pico;
#[cfg(feature = "hardware")]
pub mod saleae;
#[cfg(feature = "hardware")]
pub mod sigrok;
#[cfg(feature = "hardware")]
pub mod slogic;
#[cfg(feature = "hardware")]
pub mod sump;
#[cfg(feature = "hardware")]
pub mod mso9200;
#[cfg(feature = "hardware")]
mod saleae_cal;
#[cfg(feature = "hardware")]
pub mod saleae_pro;
#[cfg(feature = "hardware")]
mod usb_stream;

use crate::engine::DeviceStart;
use serde::{Deserialize, Serialize};
#[cfg(feature = "hardware")]
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

/// Adjustable input logic threshold specification (e.g., Sipeed SLogic16U3 0.0–6.0 V).
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoltageThresholdSpec {
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub default: f64,
    /// The only thresholds there are, ascending, when they aren't evenly spaced steps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<&'static [f64]>,
}

/// Analog inputs of a streaming device. They can have a sample rate of their own.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalogSpec {
    /// Names of the inputs, by number.
    pub channels: Vec<String>,
    /// Sample rates to choose from; 0 stands for the rate of the digital channels.
    pub samplerates: Vec<u64>,
    pub default_samplerate: u64,
    /// Inputs recorded when nothing is chosen.
    pub default_channels: Vec<u8>,
    /// On devices with `digital_limits`: the most digital channels next to analog, by analog
    /// rate, then number of analog channels less one, then the device's sample rates.
    #[serde(default)]
    pub digital: Vec<Vec<Vec<u8>>>,
    /// For each analog rate, the most analog channels, whatever is recorded with them.
    /// Empty when they all fit at every rate.
    #[serde(default)]
    pub alone: Vec<u8>,
    /// Adjustable input stage, on oscilloscopes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeSpec>,
}

/// What an oscilloscope's input stage offers.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeSpec {
    /// Ranges in mV per division at the device's input.
    pub ranges_mv: Vec<u32>,
    pub default_range_mv: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Coupling {
    Ac,
    #[default]
    Dc,
    Gnd,
}

/// Input stage of one analog input.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeChannel {
    /// Range in mV per division at the device's input, so without the probe's attenuation.
    pub range_mv: u32,
    #[serde(default)]
    pub coupling: Coupling,
    /// Attenuation of the probe: 1, 10, ...
    pub probe: f64,
}

impl ScopeSpec {
    /// The settings of `inputs` inputs; those left out get the defaults.
    fn choose(&self, inputs: usize, wanted: &[ScopeChannel]) -> Result<Vec<ScopeChannel>, String> {
        let default = ScopeChannel { range_mv: self.default_range_mv, coupling: Coupling::Dc, probe: 1.0 };
        let all: Vec<ScopeChannel> = (0..inputs).map(|i| *wanted.get(i).unwrap_or(&default)).collect();
        for (i, c) in all.iter().enumerate() {
            if !self.ranges_mv.contains(&c.range_mv) {
                return Err(format!("A{i} has no range of {} mV per division", c.range_mv));
            }
            if !(c.probe.is_finite() && c.probe > 0.0) {
                return Err(format!("The probe of A{i} needs an attenuation above 0"));
            }
        }
        Ok(all)
    }
}

impl AnalogSpec {
    /// The inputs and rate to record, checked and in order.
    pub fn choose(&self, wanted: Option<&AnalogSettings>) -> Result<AnalogSettings, String> {
        let scope = |wanted: &[ScopeChannel]| self.scope.as_ref().map_or(Ok(Vec::new()), |s| s.choose(self.channels.len(), wanted));
        let Some(wanted) = wanted else {
            return Ok(AnalogSettings { channels: self.default_channels.clone(), samplerate: self.default_samplerate, trigger: None, scope: scope(&[])? });
        };
        let mut channels = wanted.channels.clone();
        channels.sort_unstable();
        channels.dedup();
        if let Some(c) = channels.iter().find(|&&c| c as usize >= self.channels.len()) {
            return Err(format!("There is no analog input A{c}"));
        }
        if !channels.is_empty() && !self.samplerates.contains(&wanted.samplerate) {
            return Err(format!("The device has no analog sample rate of {} Hz", wanted.samplerate));
        }
        if let Some(t) = &wanted.trigger {
            if !channels.contains(&t.channel) {
                return Err(format!("The trigger uses A{}, which isn't being recorded", t.channel));
            }
            if !t.level.is_finite() {
                return Err("The trigger level isn't a voltage".into());
            }
        }
        Ok(AnalogSettings { channels, samplerate: wanted.samplerate, trigger: wanted.trigger, scope: scope(&wanted.scope)? })
    }
}

/// Inputs to record as analog.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalogSettings {
    pub channels: Vec<u8>,
    /// 0 = the rate of the digital channels.
    pub samplerate: u64,
    /// Starts the capture, instead of digital conditions. Its channel is one of `channels`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<AnalogTrigger>,
    /// Input stages by input number, on devices with a `ScopeSpec`; the default for those left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<ScopeChannel>,
}

/// An analog input rising or falling through a level.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnalogTrigger {
    pub channel: u8,
    pub rising: bool,
    /// Volts, at the tip of the probe if there is one.
    pub level: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub channels: usize,
    pub samplerates: Vec<u64>,
    pub default_samplerate: u64,
    /// Human-readable note, e.g. "firmware will be uploaded".
    pub note: Option<String>,
    /// Firmware file the board needs but none of the firmware folders has.
    pub missing_firmware: Option<String>,
    /// On Windows, true when a supported USB analyzer is not bound to WinUSB
    /// and needs driver provisioning before Edgewise can open it.
    pub needs_winusb_driver: bool,
    /// Software-adjustable input voltage threshold range, when supported by hardware.
    pub voltage_threshold: Option<VoltageThresholdSpec>,
    /// Fixed hardware sample buffer depth for buffered single-shot analyzers (e.g. OLS/SUMP).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_samples: Option<u64>,
    /// Serial port path for user-connected serial analyzers (e.g. `/dev/cu.usbserial-...`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_name: Option<String>,
    /// Configured serial baud rate for user-connected serial analyzers (e.g. 115200).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baud_rate: Option<u32>,
    /// USB Vendor ID for USB-backed serial analyzers (e.g. `0x0403` FTDI, `0x04d8` OLS).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vid: Option<u16>,
    /// USB Product ID for USB-backed serial analyzers (e.g. `0x6001` FT232R, `0xfc92` OLS).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u16>,
    /// USB serial number for USB-backed serial analyzers (used for pair-once auto-reconnect).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
    /// True when this serial analyzer matches a user-paired USB serial entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired: Option<bool>,
    /// Inputs that can be recorded as analog, on streaming devices that offer a choice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analog: Option<AnalogSpec>,
    /// The most digital channels at each of `samplerates` without analog, on devices that
    /// can record any set of them. Others always record all their channels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digital_limits: Option<Vec<u8>>,
}

impl DeviceInfo {
    /// The digital channels to record, as a mask: those wanted, or without a wish as many as
    /// fit next to `analog`, from channel 0 up. Refuses what the device can't do.
    pub fn choose_digital(&self, samplerate: u64, analog: &AnalogSettings, wanted: Option<&[u8]>) -> Result<u64, String> {
        let all = crate::capture::all_channels_mask(self.channels);
        let inputs = analog.channels.len();
        let spec = self.analog.as_ref();
        let analog_rate = spec.and_then(|s| s.samplerates.iter().position(|&r| r == analog.samplerate));
        if let Some(&most) = spec.zip(analog_rate).and_then(|(s, r)| s.alone.get(r)).filter(|&&most| inputs > most as usize) {
            return Err(format!("At most {most} analog channels fit at this analog rate, not {inputs}"));
        }
        if wanted.is_some_and(|w| w.is_empty()) {
            return if inputs > 0 { Ok(0) } else { Err("No channels are switched on".into()) };
        }
        let rate = self.samplerates.iter().position(|&r| r == samplerate);
        let limits = match (inputs, spec.zip(analog_rate)) {
            (0, _) | (_, None) => self.digital_limits.as_ref(),
            (n, Some((s, r))) => s.digital.get(r).and_then(|by_count| by_count.get(n - 1)),
        };
        let limit = limits.zip(rate).and_then(|(l, r)| l.get(r)).map_or(self.channels, |&l| l as usize);
        if limit == 0 {
            return Err("Too many analog channels for these rates".into());
        }
        let Some(wanted) = wanted else {
            return Ok(all & crate::capture::all_channels_mask(limit));
        };
        if let Some(c) = wanted.iter().find(|&&c| c as usize >= self.channels) {
            return Err(format!("There is no digital channel D{c}"));
        }
        let mask = wanted.iter().fold(0u64, |m, &c| m | 1 << c);
        let count = mask.count_ones();
        if count as usize > limit {
            return Err(format!("At most {limit} digital channels fit at these rates, not {count}"));
        }
        Ok(mask)
    }
}

static ON_SHUTDOWN: parking_lot::Mutex<Vec<fn()>> = parking_lot::Mutex::new(Vec::new());

/// For a driver that keeps its device open between captures, to start the next one faster:
/// `release` is called when the program ends.
pub fn on_shutdown(release: fn()) {
    let mut all = ON_SHUTDOWN.lock();
    if !all.iter().any(|f| std::ptr::fn_addr_eq(*f, release)) {
        all.push(release);
    }
}

/// Releases the devices kept open.
pub fn shutdown() {
    let all = std::mem::take(&mut *ON_SHUTDOWN.lock());
    all.into_iter().for_each(|release| release());
}

/// One recording into a device's own memory.
pub struct BlockRequest<'a> {
    /// Rate, length (0 = all that fits), channels and trigger. They are those `prepare` was
    /// given, except that the triggers are left out when another device has triggered already.
    pub settings: &'a DeviceStart,
    /// Share of the samples before the trigger, 0 to 1.
    pub pretrigger: f64,
}

/// What `Driver::capture_block` recorded.
pub struct Block {
    /// Like the samples `Driver::acquire` sends.
    pub digital: Vec<u8>,
    /// Volts, by position among `Driver::analog_channels`.
    pub analog: Vec<Vec<f32>>,
    pub trigger: Option<u64>,
}

/// How far `Driver::capture_block` is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BlockState {
    /// The first sample is being recorded.
    Started,
    /// Waiting for the trigger.
    Armed,
    /// The trigger came just now. Always reported before returning a block with a trigger.
    Triggered,
}

pub trait Driver: Send {
    fn channels(&self) -> usize;
    /// Takes the settings of the next capture and refuses those the device can't do.
    /// Called before the methods that describe the capture.
    fn prepare(&mut self, _settings: &DeviceStart) -> Result<(), String> {
        Ok(())
    }
    /// Optional analog channel names streamed alongside digital channels.
    fn analog_channels(&self) -> Vec<String> {
        Vec::new()
    }
    /// Sample rate of the analog channels, when it isn't that of the digital ones.
    fn analog_samplerate(&self) -> Option<u64> {
        None
    }
    /// Digital channels being recorded, as a mask, when they aren't all. The others read low.
    fn recorded(&self) -> Option<u64> {
        None
    }
    /// Something the user should know about the capture just made.
    fn notice(&self) -> Option<String> {
        None
    }
    /// Optional input voltage threshold in volts (no-op for fixed-threshold hardware).
    fn set_voltage_threshold(&mut self, _volts: f64) {}
    /// Optional sample count limit hint for single-shot buffered analyzers (0 = device max / until stopped).
    fn set_sample_limit(&mut self, _limit: u64) {}
    /// True for a device that fills its own memory first and sends the samples afterwards.
    fn is_buffered(&self) -> bool {
        self.block_mode()
    }
    /// True for a device that also has its own trigger, like an oscilloscope. It is used
    /// through `capture_block` instead of `acquire`.
    fn block_mode(&self) -> bool {
        false
    }
    /// Whether `capture_block` can do this, without touching the device.
    fn check_block(&self, _request: &BlockRequest) -> Result<(), String> {
        Ok(())
    }
    /// Opens the device and sets it up as `capture_block` will need it, as far as that takes
    /// time. When several devices record together, none starts before this is done.
    fn make_ready(&mut self, _request: &BlockRequest, _stop: &AtomicBool, _progress: &dyn Fn(&str)) -> Result<(), String> {
        Ok(())
    }
    /// Records one block; `None` when `stop` was set meanwhile. Can be called again and again.
    fn capture_block(
        &mut self,
        _request: &BlockRequest,
        _stop: &AtomicBool,
        _on: &dyn Fn(BlockState),
        _progress: &dyn Fn(&str),
    ) -> Result<Option<Block>, String> {
        Err("This device streams its samples".into())
    }
    /// Stream samples into `sink` until it returns false or `stop` is set.
    fn acquire(
        &mut self,
        samplerate: u64,
        sink: &mut dyn FnMut(&[u8]) -> bool,
        stop: &AtomicBool,
        progress: &dyn Fn(&str),
    ) -> Result<(), String>;
    /// Stream synchronized digital + analog samples. Analog samples go to their sink before the
    /// digital ones covering the same time. Defaults to digital-only `acquire`.
    fn acquire_mixed(
        &mut self,
        samplerate: u64,
        sink: &mut dyn FnMut(&[u8]) -> bool,
        _analog_sink: &mut dyn FnMut(usize, &[f32]),
        stop: &AtomicBool,
        progress: &dyn Fn(&str),
    ) -> Result<(), String> {
        self.acquire(samplerate, sink, stop, progress)
    }
}

/// A device that went quiet mid-capture; `why` is an optional " (reason)".
#[cfg(feature = "hardware")]
pub(crate) fn stall_message(samples: u64, why: &str) -> String {
    format!(
        "Device stopped sending after {samples} samples{why}. Captured data was kept. \
         Try another cable or USB port, or a lower sample rate."
    )
}

/// Deterministic FNV-1a 64-bit hash of USB bus identifier and physical port chain.
#[cfg(feature = "hardware")]
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub(crate) fn port_key_from_parts(bus_id: &str, port_chain: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bus_id.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^= 0xff;
    h = h.wrapping_mul(0x0100_0000_01b3);
    for &p in port_chain {
        h ^= p as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Stable-ish physical USB port identity, unchanged across device re-enumeration.
#[cfg(feature = "hardware")]
pub(crate) fn usb_port_key(d: &nusb::DeviceInfo) -> u64 {
    #[cfg(target_os = "macos")]
    {
        d.location_id() as u64
    }
    #[cfg(not(target_os = "macos"))]
    {
        let bus = d.bus_id();
        let chain = d.port_chain();
        #[cfg(target_os = "windows")]
        if bus.is_empty() && chain.is_empty() {
            return d.port_number() as u64;
        }
        port_key_from_parts(bus, chain)
    }
}

/// True when a Windows USB service name is compatible with `nusb`'s WinUSB backend.
///
/// `WinUSB` binds directly; `usbccgp` is Windows' composite parent driver whose
/// child interface may be bound to WinUSB. Anything else (no driver, `CyUSB3`,
/// `libusbK`, `libusb0`, vendor drivers) cannot be opened by `nusb` until WinUSB
/// is installed.
#[cfg(feature = "hardware")]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn driver_is_winusb_compatible(driver: Option<&str>) -> bool {
    matches!(
        driver.map(str::trim),
        Some(s) if s.eq_ignore_ascii_case("winusb") || s.eq_ignore_ascii_case("usbccgp")
    )
}

/// On Windows, true when `d` is bound to a non-WinUSB driver (or has no driver).
#[cfg(feature = "hardware")]
pub(crate) fn usb_needs_winusb_driver(d: &nusb::DeviceInfo) -> bool {
    #[cfg(target_os = "windows")]
    {
        !driver_is_winusb_compatible(d.driver())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = d;
        false
    }
}

/// True when a `nusb::Error` indicates that Windows lacks a WinUSB driver binding.
#[cfg(feature = "hardware")]
pub(crate) fn is_missing_winusb_error(err: &nusb::Error) -> bool {
    if err.kind() == nusb::ErrorKind::Unsupported {
        return true;
    }
    let low = err.to_string().to_ascii_lowercase();
    low.contains("incompatible driver") || low.contains("winusb driver")
}

/// Clear user-facing message when a Windows board lacks a WinUSB driver binding.
#[cfg(feature = "hardware")]
pub(crate) fn missing_winusb_message(name: &str) -> String {
    format!(
        "{name} needs the Windows WinUSB driver before Edgewise can capture from it. \
         Click \"Install USB driver\" to set it up automatically."
    )
}

/// Native USB/serial boards (FX2, Saleae, Sipeed SLogic, Pico, dedicated OLS & paired/connected SUMP), then devices from the last sigrok scan, then Demo.
#[cfg(feature = "hardware")]
pub fn list(fw_dirs: &[PathBuf], sigrok: &[sigrok::SigrokDevice]) -> Vec<DeviceInfo> {
    let mut v = fx2lafw::scan(fw_dirs);
    v.extend(saleae_pro::scan(fw_dirs));
    v.extend(mso9200::scan(fw_dirs));
    v.extend(saleae::scan(fw_dirs));
    v.extend(slogic::scan());
    v.extend(pico::scan());
    v.extend(sump::scan());
    v.extend(sigrok.iter().map(|d| d.info.clone()));
    v.extend(demo::infos());
    v
}

#[cfg(not(feature = "hardware"))]
pub fn list_demo_only() -> Vec<DeviceInfo> {
    vec![demo::info()]
}

#[cfg(feature = "hardware")]
pub fn open(id: &str, fw_dirs: &[PathBuf], sigrok: &[sigrok::SigrokDevice]) -> Result<Box<dyn Driver>, String> {
    if let Some(d) = demo::open(id) {
        return Ok(d);
    }
    if id.starts_with("fx2:") {
        return Ok(Box::new(fx2lafw::Fx2::new(id, fw_dirs.to_vec())?));
    }
    if id.starts_with(saleae_pro::ID_PREFIX) {
        return Ok(Box::new(saleae_pro::LogicPro16::new(id, fw_dirs.to_vec())?));
    }
    if id.starts_with("mso9200:") {
        return Ok(Box::new(mso9200::Mso9200::new(id, fw_dirs.to_vec())?));
    }
    if id.starts_with("saleae:") {
        return Ok(Box::new(saleae::Saleae::new(id, fw_dirs.to_vec())?));
    }
    if id.starts_with("slogic:") {
        return Ok(Box::new(slogic::SLogic::new(id)?));
    }
    if id.starts_with("pico:") {
        return pico::open(id);
    }
    if id.starts_with(sump::ID_PREFIX) {
        return sump::open(id);
    }
    if id.starts_with("sigrok:") {
        let dev = sigrok.iter().find(|d| d.info.id == id).ok_or_else(|| format!("Device {id} not found; rescan devices"))?;
        return Ok(Box::new(sigrok::Sigrok::new(dev.clone())));
    }
    Err(format!("Unknown device {id}"))
}

#[cfg(not(feature = "hardware"))]
pub fn open_demo_only(id: &str) -> Result<Box<dyn Driver>, String> {
    if let Some(d) = demo::open(id) {
        return Ok(d);
    }
    Err(format!("Device {id} is not available in the read-only web viewer"))
}

#[cfg(all(test, feature = "hardware"))]
mod tests {
    use super::*;

    #[test]
    fn winusb_driver_compatibility_checks_service_names() {
        assert!(driver_is_winusb_compatible(Some("WinUSB")));
        assert!(driver_is_winusb_compatible(Some("winusb")));
        assert!(driver_is_winusb_compatible(Some(" WINUSB ")));
        assert!(driver_is_winusb_compatible(Some("usbccgp")));
        assert!(driver_is_winusb_compatible(Some("USBCCGP")));
        assert!(!driver_is_winusb_compatible(None));
        assert!(!driver_is_winusb_compatible(Some("")));
        assert!(!driver_is_winusb_compatible(Some("libusbK")));
        assert!(!driver_is_winusb_compatible(Some("libusb0")));
        assert!(!driver_is_winusb_compatible(Some("CyUSB3")));
        assert!(!driver_is_winusb_compatible(Some("SaleaeLogic")));
    }

    #[test]
    fn missing_winusb_message_is_clear_and_actionable() {
        let msg = missing_winusb_message("Saleae Logic (FX2 clone)");
        assert!(msg.contains("WinUSB driver"));
        assert!(msg.contains("Install USB driver"));
    }
}
