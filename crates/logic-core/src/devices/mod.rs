//! Capture sources.

pub mod demo;
#[cfg(feature = "hardware")]
pub mod fx2lafw;
#[cfg(feature = "hardware")]
pub mod mso9200;
#[cfg(feature = "hardware")]
pub mod pico;
#[cfg(feature = "hardware")]
pub mod saleae;
#[cfg(feature = "hardware")]
mod saleae_cal;
#[cfg(feature = "hardware")]
pub mod saleae_pro;
#[cfg(feature = "hardware")]
pub mod sigrok;
#[cfg(feature = "hardware")]
pub mod slogic;
#[cfg(feature = "hardware")]
pub mod sump;

use crate::engine::StartOptions;
use crate::trigger::{PulseTrigger, TriggerTerm};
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
    /// The only values the hardware has, when it can't set every step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choices: Option<&'static [f64]>,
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
    /// Analog front end, when the device is an oscilloscope.
    pub scope: Option<ScopeSpec>,
    /// Inputs that can also be recorded as analog, on streaming devices.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analog: Option<AnalogSpec>,
}

/// What a device that streams analog next to digital samples can record.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalogSpec {
    pub channels: Vec<String>,
    pub samplerates: Vec<u64>,
    pub default_samplerate: u64,
    /// Digital channels recorded, from channel 0 up, by analog rate, then number of
    /// analog channels less one, then the device's sample rates; 0 = not possible.
    pub digital: Vec<Vec<Vec<u8>>>,
}

/// Inputs to also record as analog.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalogSettings {
    pub channels: Vec<u8>,
    pub samplerate: u64,
}

/// What an oscilloscope's front end offers.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeSpec {
    pub channels: Vec<String>,
    /// Ranges in mV per division at the scope's input.
    pub ranges_mv: Vec<u32>,
    /// Longest capture, in samples.
    pub max_samples: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Coupling {
    Ac,
    #[default]
    Dc,
    Gnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeChannel {
    /// Range in mV per division at the scope's input.
    pub range_mv: u32,
    #[serde(default)]
    pub coupling: Coupling,
    /// Attenuation of the probe: 1, 10, ...
    pub probe: f64,
}

impl Default for ScopeChannel {
    fn default() -> Self {
        ScopeChannel { range_mv: 1000, coupling: Coupling::Dc, probe: 1.0 }
    }
}

/// Edge trigger on an analog channel.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnalogTrigger {
    pub channel: usize,
    pub rising: bool,
    /// Volts at the probe tip.
    pub level: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeSettings {
    /// Channels left out use the defaults.
    #[serde(default)]
    pub channels: Vec<ScopeChannel>,
    #[serde(default)]
    pub trigger: Option<AnalogTrigger>,
}

/// What to record, for devices with their own memory and trigger.
pub struct BlockRequest<'a> {
    pub samplerate: u64,
    /// 0 = as many as fit.
    pub samples: u64,
    pub trigger: &'a [TriggerTerm],
    pub pulse_trigger: Option<&'a PulseTrigger>,
    /// Share of the samples before the trigger, 0 to 1.
    pub pretrigger: f64,
    pub scope: &'a ScopeSettings,
}

/// One finished record of a device with its own memory.
pub struct Block {
    pub digital: Vec<u8>,
    pub analog: Vec<Vec<f32>>,
    pub trigger: Option<u64>,
}

pub trait Driver: Send {
    fn channels(&self) -> usize;
    /// Optional analog channel names streamed alongside digital channels.
    fn analog_channels(&self) -> Vec<String> {
        Vec::new()
    }
    /// Optional input voltage threshold in volts (no-op for fixed-threshold hardware).
    fn set_voltage_threshold(&mut self, _volts: f64) {}
    /// Optional sample count limit hint for single-shot buffered analyzers (0 = device max / until stopped).
    fn set_sample_limit(&mut self, _limit: u64) {}
    /// Take the settings of the coming capture, and refuse what the device can't do.
    fn prepare(&mut self, _opts: &StartOptions) -> Result<(), String> {
        Ok(())
    }
    /// Analog sample rate, when it isn't the digital one.
    fn analog_samplerate(&self) -> Option<u64> {
        None
    }
    /// Something the user should know about the capture just made.
    fn notice(&self) -> Option<String> {
        None
    }
    /// Stream samples into `sink` until it returns false or `stop` is set.
    fn acquire(
        &mut self,
        samplerate: u64,
        sink: &mut dyn FnMut(&[u8]) -> bool,
        stop: &AtomicBool,
        progress: &dyn Fn(&str),
    ) -> Result<(), String>;
    /// Stream synchronized digital + analog samples. Defaults to digital-only `acquire`.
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
    /// True for a device that records into its own memory with its own trigger.
    /// It is used through `capture_block` instead of `acquire`.
    fn block_mode(&self) -> bool {
        false
    }
    /// Analog channels available in block mode at this sample rate.
    fn block_analog_channels(&self, _samplerate: u64) -> Vec<String> {
        Vec::new()
    }
    /// Whether `capture_block` can do this, without touching the device.
    fn check_block(&self, _req: &BlockRequest) -> Result<(), String> {
        Ok(())
    }
    /// Record one block; `None` when stopped. Calls `waiting` when
    /// recording has started, and again when it begins or stops waiting for a trigger.
    fn capture_block(
        &mut self,
        _req: &BlockRequest,
        _stop: &AtomicBool,
        _waiting: &dyn Fn(bool),
        _progress: &dyn Fn(&str),
    ) -> Result<Option<Block>, String> {
        Err("This device streams".into())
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
    v.extend(saleae::scan(fw_dirs));
    v.extend(saleae_pro::scan(fw_dirs));
    v.extend(slogic::scan());
    v.extend(mso9200::scan(fw_dirs));
    v.extend(pico::scan());
    v.extend(sump::scan());
    v.extend(sigrok.iter().map(|d| d.info.clone()));
    v.push(demo::info());
    v
}

#[cfg(not(feature = "hardware"))]
pub fn list_demo_only() -> Vec<DeviceInfo> {
    vec![demo::info()]
}

#[cfg(feature = "hardware")]
pub fn open(id: &str, fw_dirs: &[PathBuf], sigrok: &[sigrok::SigrokDevice]) -> Result<Box<dyn Driver>, String> {
    if id == demo::ID {
        return Ok(Box::new(demo::Demo));
    }
    if id.starts_with("fx2:") {
        return Ok(Box::new(fx2lafw::Fx2::new(id, fw_dirs.to_vec())?));
    }
    if id.starts_with(saleae_pro::ID_PREFIX) {
        return Ok(Box::new(saleae_pro::LogicPro16::new(id, fw_dirs.to_vec())?));
    }
    if id.starts_with("saleae:") {
        return Ok(Box::new(saleae::Saleae::new(id, fw_dirs.to_vec())?));
    }
    if id.starts_with("slogic:") {
        return Ok(Box::new(slogic::SLogic::new(id)?));
    }
    if id.starts_with("mso9200:") {
        return Ok(Box::new(mso9200::Mso9200::new(id, fw_dirs.to_vec())?));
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
    if id == demo::ID {
        return Ok(Box::new(demo::Demo));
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
