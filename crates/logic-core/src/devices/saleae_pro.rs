//! Native USB driver for the Saleae Logic Pro 16 (`21a9:1006`), digital and analog.
//!
//! The device has a Cypress FX3 USB controller, a Lattice ECP5 FPGA and no storage
//! for either, so after each power-up the host loads the FX3 firmware (the device
//! then re-enumerates) and the FPGA bitstream. Commands go out on `0x01` with
//! replies on `0x81`; samples arrive on `0x82` without headers or counters.
//!
//! The firmware stops responding until unplugged when it gets a command it doesn't
//! know, and command `0x06` writes the EEPROM that holds the serial number and board
//! revision. Send only the commands listed below.
//!
//! Like the Logic 8's, the firmware files are Saleae's: they are never shipped, and
//! are copied out of an installed Logic 2 only after the user has agreed to it.

use super::saleae::{
    find_cached_file, find_subslice, format_open_error, read_logic2_library, write_cache, LATTICE_MAGIC, LATTICE_TAIL,
    VID_SALEAE,
};
use super::saleae_cal::{corrections, Correction, Lane, LaneFilter, LANES};
use super::usb_stream::{stream_bulk_in, Unpack};
use super::{is_missing_winusb_error, missing_winusb_message, usb_needs_winusb_driver, AnalogSettings, AnalogSpec, DeviceInfo, Driver, VoltageThresholdSpec};
use crate::engine::DeviceStart;
use nusb::transfer::{Buffer, Bulk, ControlOut, ControlType, In, Out, Recipient, TransferError};
use nusb::{Endpoint, MaybeFuture};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

pub const PID_LOGIC_PRO_16: u16 = 0x1006;
pub const ID_PREFIX: &str = "saleae:21a9:1006:";
const NAME: &str = "Saleae Logic Pro 16";
const CHANNELS: usize = 16;

/// `bcdDevice` while the FX3 boot loader waits for firmware.
const BCD_BOOT_LOADER: u16 = 0x0100;

const EP_CMD_OUT: u8 = 0x01;
const EP_CMD_IN: u8 = 0x81;
const EP_DATA_IN: u8 = 0x82;

const CMD_ARM: u8 = 0x01;
const CMD_DISARM: u8 = 0x02;
const CMD_EEPROM_READ: u8 = 0x07;
const CMD_PING: u8 = 0x7d;
const CMD_FPGA_RESET: u8 = 0x7e;
const CMD_FPGA_UPLOAD: u8 = 0x7f;
const CMD_WRITE_REGS: u8 = 0x80;
const CMD_READ_REGS: u8 = 0x81;

const REG_CONTROL: u8 = 0x00;
const REG_POWER: u8 = 0x15;
const REG_STATUS: u8 = 0x40;
const REG_SCRATCH: u8 = 0x7f;
const STATUS_OVERFLOW: u8 = 0x01;
const STATUS_READY: u8 = 0x20;

/// Sets the scrambling state to zero, where it stays, so all later packets are plain.
const RESEED_TO_ZERO: [u8; 5] = [0x20, 0x24, 0x4b, 0x35, 0x8e];

/// The base clock divided by 1, 2, 4 or a multiple of 5. Below 1 MS/s the device sends
/// data faster than the rate it was set to.
const BASE_CLOCK_HZ: u64 = 500_000_000;
const SAMPLERATES: &[u64] = &[
    1_000_000, 2_000_000, 2_500_000, 4_000_000, 5_000_000, 6_250_000, 10_000_000,
    12_500_000, 20_000_000, 25_000_000, 50_000_000, 100_000_000, 125_000_000, 250_000_000, 500_000_000,
];
/// The highest rate that records all 16 channels on USB 2 as well as USB 3.
const DEFAULT_SAMPLERATE: u64 = 12_500_000;

/// Rates that Logic 2 has calibrations for.
const ANALOG_CLOCK_HZ: u64 = 50_000_000;
const ANALOG_RATES: &[u64] = &[781_250, 1_562_500, 3_125_000, 6_250_000, 12_500_000, 50_000_000];
const DEFAULT_ANALOG_RATE: u64 = 3_125_000;
/// The inputs measure up to about 10.6 V either way, less with some calibrations.
const MAX_TRIGGER_V: f64 = 10.0;

/// Highest data rates seen to run without losing samples, in bytes per second.
const USB3_BYTES_PER_S: u64 = 275_000_000;
const USB2_BYTES_PER_S: u64 = 37_500_000;

/// The settings for 1.2, 1.8 and 3.3 V logic, in register order, as switching levels
/// like those of other devices. The real levels were not measured.
const THRESHOLDS: &[f64] = &[0.6, 0.9, 1.5];
const DEFAULT_THRESHOLD: f64 = 1.5;

const FX3_CACHE: &str = "saleae-logicpro16-fx3.img";
const BITSTREAM_CACHE: &str = "saleae-logicpro16-rev10.bitstream";
const NOT_CALIBRATED: &str = "Voltages may be off by about 0.25 V: Saleae Logic 2 has no calibration for this device on this computer. Connect it to Logic 2 once to get it.";
const SUPPORTED_REV: u8 = 10;
const NOT_IMPORTED: &str = "Saleae Logic Pro 16 firmware hasn't been imported. Start a capture from the app to import it from Saleae Logic 2.";

// ---- Firmware files ----

const FX3_MAGIC: &[u8] = &[0x43, 0x59, 0x1c, 0xb0];

#[derive(Debug, PartialEq)]
struct Fx3Image<'a> {
    sections: Vec<(u32, &'a [u8])>,
    entry: u32,
    /// Length of the whole image in bytes.
    len: usize,
}

/// Parses the FX3 image at the start of `data` and checks its checksum.
fn parse_fx3(data: &[u8]) -> Option<Fx3Image<'_>> {
    let word = |at: usize| Some(u32::from_le_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?));
    if !data.starts_with(FX3_MAGIC) {
        return None;
    }
    let (mut at, mut sum, mut sections) = (4usize, 0u32, Vec::new());
    loop {
        let (words, address) = (word(at)? as usize, word(at + 4)?);
        at += 8;
        if words == 0 {
            return (word(at)? == sum && !sections.is_empty()).then_some(Fx3Image { sections, entry: address, len: at + 4 });
        }
        let body = data.get(at..at.checked_add(words.checked_mul(4)?)?)?;
        sum = body.chunks_exact(4).fold(sum, |s, w| s.wrapping_add(u32::from_le_bytes([w[0], w[1], w[2], w[3]])));
        sections.push((address, body));
        at += body.len();
    }
}

/// The FX3 image whose USB descriptor names the Logic Pro 16.
fn find_fx3_image(library: &[u8]) -> Option<&[u8]> {
    let [v0, v1] = VID_SALEAE.to_le_bytes();
    let [p0, p1] = PID_LOGIC_PRO_16.to_le_bytes();
    let mut pos = 0;
    while let Some(start) = find_subslice(library, FX3_MAGIC, pos) {
        pos = start + 4;
        let Some(image) = parse_fx3(&library[start..]) else { continue };
        if image.sections.iter().any(|(_, d)| find_subslice(d, &[v0, v1, p0, p1], 0).is_some()) {
            return Some(&library[start..start + image.len]);
        }
    }
    None
}

/// The FPGA bitstream for board revision 10.
fn find_bitstream(library: &[u8]) -> Option<&[u8]> {
    let mut pos = 0;
    while let Some(start) = find_subslice(library, LATTICE_MAGIC, pos) {
        pos = start + LATTICE_MAGIC.len();
        let header = &library[start..(start + 512).min(library.len())];
        let has = |text: &[u8]| find_subslice(header, text, 0).is_some();
        if has(b"Design name: Logic_Pro16_Top") && has(b"Part: LFE5U-45F-7") {
            let tail = find_subslice(library, LATTICE_TAIL, pos)?;
            return Some(&library[start..tail + LATTICE_TAIL.len()]);
        }
    }
    None
}

/// Whether a missing firmware file reported by `scan` belongs to this driver.
pub fn owns_firmware(file: &str) -> bool {
    file.starts_with("saleae-logicpro16")
}

fn firmware_imported(fw_dirs: &[PathBuf]) -> bool {
    [FX3_CACHE, BITSTREAM_CACHE].iter().all(|f| find_cached_file(fw_dirs, f).is_some())
}

/// Copies the Logic Pro 16 firmware out of an installed Saleae Logic 2 (or the given
/// AppImage, folder or library) into the first firmware folder, and returns how many
/// files it wrote. Call only after the user has explicitly agreed to the copy.
pub fn import_from_logic2(fw_dirs: &[PathBuf], source: Option<&Path>) -> Result<usize, String> {
    let dir = fw_dirs.first().ok_or("No firmware folder to import into")?;
    let (label, library) = read_logic2_library(fw_dirs, source)?;
    let missing = |what: &str| format!("Could not locate the Logic Pro 16 {what} inside {label}");
    let fx3 = find_fx3_image(&library).ok_or_else(|| missing("FX3 firmware"))?;
    let bitstream = find_bitstream(&library).ok_or_else(|| missing("FPGA bitstream"))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("Creating {}: {e}", dir.display()))?;
    write_cache(dir, BITSTREAM_CACHE, bitstream)?;
    write_cache(dir, FX3_CACHE, fx3)?;
    Ok(2)
}

fn load_firmware(fw_dirs: &[PathBuf], file: &str) -> Result<Vec<u8>, String> {
    let path = find_cached_file(fw_dirs, file).ok_or(NOT_IMPORTED)?;
    std::fs::read(&path).map_err(|e| format!("Reading {}: {e}", path.display()))
}

// ---- Rates, registers and samples ----

fn link_budget(usb3: bool) -> u64 {
    if usb3 { USB3_BYTES_PER_S } else { USB2_BYTES_PER_S }
}

/// What one capture records, and how the device lays it out in frames.
#[derive(Clone, Debug, PartialEq)]
struct Plan {
    /// Rate of the device's digital side, or without digital channels that of the analog one.
    samplerate: u64,
    /// Keep one in this many digital samples.
    thin: usize,
    /// Digital channels, ascending.
    channels: Vec<u8>,
    /// Analog channels, ascending.
    analog: Vec<u8>,
    analog_rate: u64,
    /// 32-bit words per digital channel in a frame.
    digital_blocks: usize,
    /// Blocks of 8 samples per analog channel in a frame.
    analog_blocks: usize,
}

impl Plan {
    /// Records the `digital` channels, or without a choice as many as fit from channel 0 up.
    /// `None` when that is more than the link or the frame format can carry.
    ///
    /// Slow digital next to fast analog can need more analog words than a frame may hold.
    /// The device then takes digital samples at a multiple of `samplerate`.
    fn new(samplerate: u64, digital: Option<&[u8]>, analog: &[u8], analog_rate: u64, usb3: bool) -> Option<Plan> {
        let at = |rate: u64, channels: Vec<u8>| {
            let mut p = Plan {
                samplerate: rate,
                thin: (rate / samplerate) as usize,
                channels,
                analog: analog.to_vec(),
                analog_rate,
                digital_blocks: 1,
                analog_blocks: 1,
            };
            if p.channels.is_empty() {
                p.digital_blocks = 0;
            } else if !analog.is_empty() {
                let g = gcd(rate, 4 * analog_rate);
                p.digital_blocks = (rate / g) as usize;
                p.analog_blocks = (4 * analog_rate / g) as usize;
            }
            let fits = p.bytes_per_s() <= link_budget(usb3) && p.digital_words() <= 255 && p.analog_words() <= 255;
            fits.then_some(p)
        };
        if samplerate == 0 || (analog_rate == 0 && !analog.is_empty()) {
            return None;
        }
        let with = |channels: Vec<u8>| {
            let multiples = SAMPLERATES.iter().filter(|&&r| r == samplerate || (!analog.is_empty() && r % samplerate == 0));
            multiples.copied().find_map(|r| at(r, channels.clone()))
        };
        match digital {
            Some([]) => (!analog.is_empty()).then(|| at(samplerate, Vec::new())).flatten(),
            Some(channels) => with(channels.to_vec()),
            None => (1..=CHANNELS as u8).rev().find_map(|n| with((0..n).collect())),
        }
    }

    fn bytes_per_s(&self) -> u64 {
        self.samplerate * self.channels.len() as u64 / 8 + self.analog_rate * self.analog.len() as u64 * 3 / 2
    }

    fn mask(&self) -> u64 {
        self.channels.iter().fold(0, |m, &c| m | 1 << c)
    }

    fn digital_words(&self) -> usize {
        self.digital_blocks * self.channels.len()
    }

    fn analog_words(&self) -> usize {
        3 * self.analog_blocks * self.analog.len()
    }

    /// Digital samples per analog sample.
    fn step(&self) -> f64 {
        self.samplerate as f64 / self.analog_rate as f64
    }

    /// How much later than digital samples the analog ones of the same moment arrive, in
    /// digital samples and without the correction filter. Negative when they are earlier.
    ///
    /// Measured on one device from edges of a signal seen both ways, at each analog rate
    /// and digital rates from 12.5 to 500 MS/s; it was right to about one digital sample.
    fn analog_delay(&self) -> f64 {
        if self.channels.is_empty() {
            return 0.0;
        }
        let decimated = if self.analog_rate < ANALOG_CLOCK_HZ { self.step() } else { 0.0 };
        430e-9 * self.samplerate as f64 + 1.25 - decimated
    }

    /// The first analog sample to keep, after at least `settle`, and the digital sample of
    /// the same moment. With several analog samples to a digital one, the one that lies
    /// closest to a digital sample.
    fn start(&self, settle: u64) -> (u64, usize) {
        let (step, extra) = (self.step(), self.analog_delay());
        let first = settle.max((extra / step).ceil().max(0.0) as u64);
        let digital = |i: u64| i as f64 * step - extra;
        let error = |i: u64| (digital(i) - digital(i).round()).abs();
        let first = (first..first + (1.0 / step).ceil() as u64).min_by(|&a, &b| error(a).total_cmp(&error(b))).unwrap_or(first);
        (first, digital(first).round() as usize)
    }
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// The most digital channels that fit; 0 when these settings aren't possible at all.
fn most_digital(samplerate: u64, analog: &[u8], analog_rate: u64, usb3: bool) -> usize {
    Plan::new(samplerate, None, analog, analog_rate, usb3).map_or(0, |p| p.channels.len())
}

fn supported_rates(usb3: bool) -> Vec<u64> {
    SAMPLERATES.iter().copied().filter(|&r| most_digital(r, &[], 0, usb3) > 0).collect()
}

/// "D0 to D3, D8" for [0, 1, 2, 3, 8].
fn name_channels(channels: &[u8]) -> String {
    channels
        .chunk_by(|a, b| a + 1 == *b)
        .map(|run| match run {
            [a] => format!("D{a}"),
            [a, .., b] => format!("D{a} to D{b}"),
            [] => String::new(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn analog_spec(usb3: bool) -> AnalogSpec {
    let rates = supported_rates(usb3);
    let inputs: Vec<u8> = (0..CHANNELS as u8).collect();
    let digital = |analog_rate, n| {
        rates.iter().map(|&r| most_digital(r, &inputs[..n], analog_rate, usb3) as u8).collect()
    };
    AnalogSpec {
        channels: inputs.iter().map(|c| format!("A{c}")).collect(),
        samplerates: ANALOG_RATES.to_vec(),
        default_samplerate: DEFAULT_ANALOG_RATE,
        default_channels: Vec::new(),
        scope: None,
        digital: ANALOG_RATES.iter().map(|&a| (1..=CHANNELS).map(|n| digital(a, n)).collect()).collect(),
        alone: ANALOG_RATES
            .iter()
            .map(|&a| (1..=CHANNELS).rev().find(|&n| Plan::new(a, Some(&[]), &inputs[..n], a, usb3).is_some()).unwrap_or(0) as u8)
            .collect(),
    }
}

fn capture_registers(plan: &Plan, threshold: f64) -> Result<Vec<(u8, u8)>, String> {
    let digital = !plan.channels.is_empty();
    if digital && !SAMPLERATES.contains(&plan.samplerate) {
        return Err(format!("Unsupported {NAME} sample rate {}", plan.samplerate));
    }
    let n = BASE_CLOCK_HZ / plan.samplerate;
    let (fast, divider) = match n {
        _ if !digital => (0, 0),
        1 => (0, 0),
        2 => (1, 0),
        4 => (2, 0),
        _ => (0, (n / 5) as u16),
    };
    let analog_divider = if plan.analog.is_empty() {
        0
    } else {
        if !ANALOG_RATES.contains(&plan.analog_rate) {
            return Err(format!("Unsupported {NAME} analog sample rate {}", plan.analog_rate));
        }
        match ANALOG_CLOCK_HZ / plan.analog_rate {
            n @ 1..=3 => n as u16 - 1,
            n => n as u16,
        }
    };
    let mask = plan.channels.iter().fold(0u16, |m, &c| m | 1 << c);
    let analog_mask = plan.analog.iter().fold(0u16, |m, &c| m | 1 << c);
    let words_per_s = (plan.bytes_per_s() / 4).max(1);
    let pacing = 100_000_000u64.div_ceil(words_per_s).min(255) as u8;
    let nearest = (0..THRESHOLDS.len())
        .min_by(|&a, &b| (THRESHOLDS[a] - threshold).abs().total_cmp(&(THRESHOLDS[b] - threshold).abs()))
        .unwrap_or(0);
    Ok(vec![
        (REG_CONTROL, 0),
        (0x08, analog_mask as u8),
        (0x09, (analog_mask >> 8) as u8),
        (0x06, mask as u8),
        (0x07, (mask >> 8) as u8),
        (0x0a, analog_divider as u8),
        (0x1b, (analog_divider >> 8) as u8),
        (0x0b, divider as u8),
        (0x0c, (divider >> 8) as u8),
        (0x1a, fast),
        (0x0d, plan.analog_words() as u8),
        (0x0e, plan.digital_words() as u8),
        (0x12, 1 << nearest),
        (0x13, 0),
        (0x14, pacing),
    ])
}

/// Transfer size and count. The total stays below the 16 MB that Linux lets a process
/// have in flight by default.
fn transfer_params(bytes_per_s: u64) -> (usize, usize, Duration) {
    const ALIGN: usize = 32 * 1024;
    let size = ((bytes_per_s / 200) as usize).div_ceil(ALIGN).clamp(1, 16) * ALIGN;
    let count = (12 * 1024 * 1024 / size).clamp(8, 32);
    let transfer_ms = size as u64 * 1000 / bytes_per_s.max(1);
    (size, count, Duration::from_millis((transfer_ms * 8).clamp(500, 4000)))
}

/// Entry `b` holds the 8 samples in byte `b`, earliest (the top bit) first, each in
/// bit 0 of a 16-bit lane.
static SPREAD: [[u64; 2]; 256] = {
    let mut table = [[0u64; 2]; 256];
    let mut b = 0;
    while b < 256 {
        let mut k = 0;
        while k < 8 {
            table[b][k / 4] |= ((b as u64 >> (7 - k)) & 1) << (16 * (k % 4));
            k += 1;
        }
        b += 1;
    }
    table
};

/// Smaller pieces aren't worth a thread.
const THREAD_MIN_BYTES: usize = 32 * 1024;

/// Turns frames into 2-byte samples and volts. Frames may be split across transfers.
///
/// A frame has 32-bit words that each hold 32 samples of one digital channel, the earliest
/// in the top bit, and then the analog blocks. Words cycle through the channels.
struct FrameUnpacker {
    frame: usize,
    digital: usize,
    /// The channel of each word, in turn.
    channels: Vec<u8>,
    carry: Vec<u8>,
    out: Vec<u8>,
    /// Bytes at the front of `out` already returned.
    returned: usize,
    analog: Option<AnalogUnpacker>,
    /// Blank samples per frame, to keep time when there are no digital channels.
    blank: usize,
    thin: usize,
    /// Samples to pass over before the next one to keep, and those kept.
    until_next: usize,
    thinned: Vec<u8>,
}

impl FrameUnpacker {
    fn new(plan: &Plan, analog: Option<AnalogUnpacker>) -> Self {
        FrameUnpacker {
            frame: (plan.digital_words() + if plan.analog.is_empty() { 0 } else { plan.analog_words() }) * 4,
            digital: plan.digital_words() * 4,
            channels: plan.channels.clone(),
            carry: Vec::new(),
            out: Vec::new(),
            returned: 0,
            analog,
            blank: if plan.channels.is_empty() { plan.analog_blocks * 8 } else { 0 },
            thin: plan.thin,
            until_next: 0,
            thinned: Vec::new(),
        }
    }

    /// Unpacks whole frames, analog on a thread of its own as either can take most of a core.
    fn unpack(&mut self, frames: &[u8]) {
        let FrameUnpacker { frame, digital, channels, out, analog, blank, .. } = self;
        let mut unpack_digital = || {
            if channels.is_empty() {
                return out.resize(out.len() + frames.len() / *frame * *blank * 2, 0);
            }
            for f in frames.chunks_exact(*frame) {
                for block in f[..*digital].chunks_exact(channels.len() * 4) {
                    Self::unpack_block(block, channels, out);
                }
            }
        };
        let Some(a) = analog else { return unpack_digital() };
        if frames.len() < THREAD_MIN_BYTES {
            unpack_digital();
            return a.lanes.unpack(frames, *frame, *digital);
        }
        std::thread::scope(|scope| {
            scope.spawn(|| a.lanes.unpack(frames, *frame, *digital));
            unpack_digital();
        });
    }

    /// Passes on what was unpacked, keeping back digital samples whose analog ones are
    /// still on their way.
    fn finish(&mut self) -> &[u8] {
        let Some(a) = &mut self.analog else {
            self.returned = self.out.len();
            return &self.out;
        };
        a.finish();
        let drop = a.skip_digital.min(self.out.len() / 2);
        a.skip_digital -= drop;
        self.out.drain(..drop * 2);
        self.returned = self.out.len().saturating_sub(a.hold_digital * 2);
        let ready = &self.out[..self.returned];
        if self.thin == 1 {
            return ready;
        }
        self.thinned.clear();
        let mut at = self.until_next;
        while at * 2 < ready.len() {
            self.thinned.extend_from_slice(&ready[at * 2..at * 2 + 2]);
            at += self.thin;
        }
        self.until_next = at - ready.len() / 2;
        &self.thinned
    }

    fn unpack_block(block: &[u8], channels: &[u8], out: &mut Vec<u8>) {
        let mut samples = [0u8; 64];
        for (group, dst) in samples.chunks_exact_mut(16).enumerate() {
            let (mut lo, mut hi) = (0u64, 0u64);
            for (word, ch) in block.chunks_exact(4).zip(channels) {
                let s = &SPREAD[word[3 - group] as usize];
                lo |= s[0] << ch;
                hi |= s[1] << ch;
            }
            dst[..8].copy_from_slice(&lo.to_le_bytes());
            dst[8..].copy_from_slice(&hi.to_le_bytes());
        }
        out.extend_from_slice(&samples);
    }
}

impl Unpack for FrameUnpacker {
    fn push<'a>(&'a mut self, mut input: &'a [u8]) -> &'a [u8] {
        self.out.drain(..self.returned);
        self.returned = 0;
        let blocks = self.digital / (self.channels.len() * 4).max(1);
        self.out.reserve((input.len() / self.frame + 1) * (blocks * 64 + self.blank * 2));
        if !self.carry.is_empty() {
            let take = (self.frame - self.carry.len()).min(input.len());
            self.carry.extend_from_slice(&input[..take]);
            input = &input[take..];
            if self.carry.len() < self.frame {
                if let Some(a) = &mut self.analog {
                    a.ready.iter_mut().for_each(Vec::clear);
                }
                return &[];
            }
            let mut whole = std::mem::take(&mut self.carry);
            self.unpack(&whole);
            whole.clear();
            self.carry = whole;
        }
        let (frames, rest) = input.split_at(input.len() / self.frame * self.frame);
        self.carry.extend_from_slice(rest);
        self.unpack(frames);
        self.finish()
    }
}

/// Up to `LANES` analog channels, filtered together.
struct LaneGroup {
    filter: LaneFilter,
    raw: Vec<Lane>,
    volts: Vec<[f32; LANES]>,
    /// Samples of each channel still to be thrown away.
    skip: [usize; LANES],
}

impl LaneGroup {
    fn run(&mut self) {
        self.filter.run(&self.raw, &mut self.volts);
        self.raw.clear();
    }
}

/// Samples filtered at a time, few enough to stay in the processor's cache.
const FILTER_BLOCK: usize = 256;

struct AnalogLanes {
    channels: usize,
    groups: Vec<LaneGroup>,
}

impl AnalogLanes {
    /// Reads the analog blocks that follow `digital` bytes in each frame.
    fn unpack(&mut self, frames: &[u8], frame: usize, digital: usize) {
        for words in frames.chunks_exact(frame).map(|f| &f[digital..]) {
            for round in words.chunks_exact(12 * self.channels) {
                for (group, blocks) in self.groups.iter_mut().zip(round.chunks(12 * LANES)) {
                    let mut raw = [[0.0; LANES]; 8];
                    for (lane, block) in blocks.chunks_exact(12).enumerate() {
                        for (pair, b) in block.chunks_exact(3).enumerate() {
                            let (lo, hi) = (b[0] as u16 | (b[1] as u16) << 8, b[1] as u16 >> 4 | (b[2] as u16) << 4);
                            // Moving 12 bits to the top and back extends the sign.
                            raw[pair * 2][lane] = ((lo << 4) as i16 >> 4) as f64;
                            raw[pair * 2 + 1][lane] = ((hi << 4) as i16 >> 4) as f64;
                        }
                    }
                    group.raw.extend_from_slice(&raw);
                    if group.raw.len() >= FILTER_BLOCK {
                        group.run();
                    }
                }
            }
        }
        self.groups.iter_mut().for_each(LaneGroup::run);
    }
}

/// Corrects analog samples and lines them up with the digital ones.
struct AnalogUnpacker {
    lanes: AnalogLanes,
    /// Volts of each channel from the latest data.
    ready: Vec<Vec<f32>>,
    /// Digital samples to drop at the start, while the filters settle.
    skip_digital: usize,
    /// The device delivers analog samples this many digital samples late.
    hold_digital: usize,
}

impl AnalogUnpacker {
    fn new(plan: &Plan, corrections: &[Correction]) -> Self {
        let step = plan.step();
        let extra = plan.analog_delay();
        let settle = corrections.iter().map(|c| c.settle).max().unwrap_or(0);
        // The capture starts at the time of analog sample `first` before the filter's delay.
        let (first, skip_digital) = plan.start(settle);
        let longest = corrections.iter().fold(0.0f64, |d, c| d.max(c.delay));
        let groups = corrections
            .chunks(LANES)
            .map(|g| LaneGroup {
                filter: LaneFilter::new(g),
                raw: Vec::new(),
                volts: Vec::new(),
                skip: std::array::from_fn(|l| g.get(l).map_or(0, |c| first as usize + c.delay.round() as usize)),
            })
            .collect();
        AnalogUnpacker {
            lanes: AnalogLanes { channels: corrections.len(), groups },
            ready: vec![Vec::new(); corrections.len()],
            skip_digital,
            hold_digital: (longest * step + extra).ceil().max(0.0) as usize,
        }
    }

    fn finish(&mut self) {
        for (i, g) in self.lanes.groups.iter_mut().enumerate() {
            for lane in 0..(self.lanes.channels - i * LANES).min(LANES) {
                let skip = g.skip[lane].min(g.volts.len());
                g.skip[lane] -= skip;
                let ready = &mut self.ready[i * LANES + lane];
                ready.clear();
                ready.extend(g.volts[skip..].iter().map(|v| v[lane]));
            }
            g.volts.clear();
        }
    }
}

/// Samples ready to be stored.
#[derive(Default)]
struct Batch {
    digital: Vec<u8>,
    analog: Vec<Vec<f32>>,
}

/// Stores one transfer's samples while unpacking the next one, as a single core can't do
/// both at the highest rates.
struct MixedPipeline {
    unpacker: FrameUnpacker,
    ready: Batch,
    next: Batch,
}

impl MixedPipeline {
    fn new(plan: &Plan, corrections: &[Correction]) -> Self {
        let unpacker = FrameUnpacker::new(plan, Some(AnalogUnpacker::new(plan, corrections)));
        MixedPipeline { unpacker, ready: Batch::default(), next: Batch::default() }
    }

    /// Returns false once `sink` has all it wants.
    fn push(&mut self, raw: &[u8], sink: &mut dyn FnMut(&[u8]) -> bool, analog_sink: &mut dyn FnMut(usize, &[f32])) -> bool {
        let MixedPipeline { unpacker, ready, next } = self;
        let more = std::thread::scope(|scope| {
            scope.spawn(|| {
                next.digital.clear();
                next.digital.extend_from_slice(unpacker.push(raw));
                if let Some(a) = &mut unpacker.analog {
                    std::mem::swap(&mut next.analog, &mut a.ready);
                    a.ready.resize_with(next.analog.len(), Vec::new);
                }
            });
            for (ch, volts) in ready.analog.iter().enumerate().filter(|(_, v)| !v.is_empty()) {
                analog_sink(ch, volts);
            }
            ready.digital.is_empty() || sink(&ready.digital)
        });
        std::mem::swap(ready, next);
        more
    }
}

/// Passes transfers on as they are.
struct Raw;

impl Unpack for Raw {
    fn push<'a>(&'a mut self, input: &'a [u8]) -> &'a [u8] {
        input
    }
}

// ---- Commands ----

/// Puts the control byte in front of a command. With the scrambling state at zero
/// that is all the framing there is.
fn packet(command: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(command.len() + 1);
    p.push(if command[0] == CMD_FPGA_UPLOAD { 0x08 } else { 0x00 });
    p.extend_from_slice(command);
    p
}

struct Session {
    out: Endpoint<Bulk, Out>,
    reply: Endpoint<Bulk, In>,
}

impl Session {
    fn open(iface: &nusb::Interface) -> Result<Session, String> {
        let out = iface.endpoint::<Bulk, Out>(EP_CMD_OUT).map_err(|e| format!("Opening {NAME} command endpoint: {e}"))?;
        let reply = iface.endpoint::<Bulk, In>(EP_CMD_IN).map_err(|e| format!("Opening {NAME} reply endpoint: {e}"))?;
        let mut s = Session { out, reply };
        let mut last = String::new();
        for attempt in 0..3 {
            if attempt > 0 {
                let _ = s.out.clear_halt().wait();
                let _ = s.reply.clear_halt().wait();
            }
            // A program that stopped halfway may have left a reply unread.
            while s.receive(1, Duration::from_millis(20)).is_ok() {}
            match s.send(RESEED_TO_ZERO.to_vec()).and_then(|()| s.command(&[CMD_PING, 0x55], 1)) {
                Ok(r) if r[0] == 0xaa => return Ok(s),
                Ok(r) => last = format!("unexpected ping reply 0x{:02x}", r[0]),
                Err(e) => last = e,
            }
        }
        Err(format!("{NAME} isn't answering ({last}). Unplug it, plug it back in and try again."))
    }

    fn send(&mut self, data: Vec<u8>) -> Result<(), String> {
        match self.out.transfer_blocking(Buffer::from(data), Duration::from_secs(1)).status {
            Ok(()) => Ok(()),
            Err(TransferError::Cancelled) => Err("sending a command timed out".into()),
            Err(e) => Err(format!("sending a command: {e}")),
        }
    }

    fn receive(&mut self, len: usize, timeout: Duration) -> Result<Vec<u8>, String> {
        let mps = self.reply.max_packet_size();
        let c = self.reply.transfer_blocking(Buffer::new(len.div_ceil(mps).max(1) * mps), timeout);
        match c.status {
            Ok(()) if c.buffer.len() >= len => Ok(c.buffer[..len].to_vec()),
            Ok(()) => Err(format!("short reply: {} of {len} bytes", c.buffer.len())),
            Err(TransferError::Cancelled) => Err("waiting for a reply timed out".into()),
            Err(e) => Err(format!("reading a reply: {e}")),
        }
    }

    fn command(&mut self, command: &[u8], reply_len: usize) -> Result<Vec<u8>, String> {
        self.send(packet(command))
            .and_then(|()| self.receive(reply_len, Duration::from_secs(1)))
            .map_err(|e| format!("{NAME} command 0x{:02x}: {e}", command[0]))
    }

    fn expect(&mut self, command: &[u8], want: &[u8]) -> Result<(), String> {
        let got = self.command(command, want.len())?;
        if got != want {
            return Err(format!("{NAME} command 0x{:02x} failed: {got:02x?}", command[0]));
        }
        Ok(())
    }

    fn write(&mut self, regs: &[(u8, u8)]) -> Result<(), String> {
        let mut cmd = vec![CMD_WRITE_REGS, regs.len() as u8];
        cmd.extend(regs.iter().flat_map(|&(r, v)| [r, v]));
        self.expect(&cmd, &[0])
    }

    fn read(&mut self, regs: &[u8]) -> Result<Vec<u8>, String> {
        let mut cmd = vec![CMD_READ_REGS, regs.len() as u8];
        cmd.extend_from_slice(regs);
        self.command(&cmd, regs.len())
    }

    fn status(&mut self) -> Result<u8, String> {
        Ok(self.read(&[REG_STATUS])?[0])
    }

    fn write_adc(&mut self, reg: u8, value: u16) -> Result<(), String> {
        let [lo, hi] = value.to_le_bytes();
        self.write(&[(0x03, reg), (0x04, lo), (0x05, hi)])
    }

    fn revision(&mut self) -> Result<u8, String> {
        let r = self.command(&[CMD_EEPROM_READ, 0x33, 0x81, 0x20, 0x00, 0x06, 0x00], 6)?;
        if &r[..3] != b"REV" {
            return Err(format!("{NAME} has no board revision in its EEPROM"));
        }
        Ok(r[3])
    }

    fn serial(&mut self) -> Result<u64, String> {
        let r = self.command(&[CMD_EEPROM_READ, 0x33, 0x81, 0x08, 0x00, 0x08, 0x00], 8)?;
        Ok(u64::from_le_bytes(r[..8].try_into().unwrap()))
    }

    fn fpga_answers(&mut self) -> Result<bool, String> {
        self.write(&[(REG_SCRATCH, 0xaa)])?;
        self.write(&[(REG_SCRATCH, 0xaa)])?;
        Ok(self.read(&[REG_SCRATCH])?[0] == 0xaa)
    }

    fn load_fpga(&mut self, bitstream: &[u8], progress: &dyn Fn(&str)) -> Result<(), String> {
        self.expect(&[CMD_FPGA_RESET], &[0])?;
        // Control byte, command and length take 4 bytes of the packet.
        let chunk = self.out.max_packet_size().min(1024) - 4;
        let mut shown = usize::MAX;
        for (i, data) in bitstream.chunks(chunk).enumerate() {
            let pct = i * chunk * 10 / bitstream.len() * 10;
            if pct != shown {
                shown = pct;
                progress(&format!("Programming Logic Pro 16 FPGA ({pct}%)…"));
            }
            let mut cmd = vec![CMD_FPGA_UPLOAD];
            cmd.extend_from_slice(&(data.len() as u16).to_le_bytes());
            cmd.extend_from_slice(data);
            self.expect(&cmd, &[0])?;
        }
        if !self.fpga_answers()? {
            return Err(format!("{NAME} FPGA did not respond after loading its bitstream"));
        }
        Ok(())
    }

    fn initialise(&mut self) -> Result<(), String> {
        let pause = |ms| std::thread::sleep(Duration::from_millis(ms));
        for (reg, value) in [
            (0x00, 0x0001),
            (0x0f, 0x0000),
            (0x11, 0x0777),
            (0x12, 0x4444),
            (0x2a, 0x1111),
            (0x2b, 0x1111),
            (0x42, 0x8040),
            (0x46, 0x8204),
        ] {
            self.write_adc(reg, value)?;
        }
        pause(10);
        self.write(&[(REG_CONTROL, 0x04)])?;
        pause(2);
        self.write(&[(REG_CONTROL, 0x00)])?;
        pause(15);
        let status = self.status()?;
        if status & STATUS_READY == 0 {
            return Err(format!("{NAME} FPGA did not become ready (status 0x{status:02x})"));
        }
        self.write(&[(REG_CONTROL, 0x08)])?;
        pause(15);
        self.write(&[(REG_CONTROL, 0x00)])?;
        pause(15);
        self.power(false)?;
        self.write(&[(REG_CONTROL, 0x00)])?;
        self.write(&[(0x12, 0x04)])?;
        self.write(&[(0x0f, 0x00), (0x10, 0x0f), (0x11, 0x00)]) // LED
    }

    /// Front end and ADC.
    fn power(&mut self, on: bool) -> Result<(), String> {
        self.write(&[(REG_POWER, if on { 0x03 } else { 0x00 })])?;
        self.write_adc(0x0f, if on { 0x0000 } else { 0x0100 })
    }

    fn stop(&mut self) -> Result<(), String> {
        self.write(&[(REG_CONTROL, 0)])?;
        self.expect(&[CMD_DISARM], &[7, 0])?;
        self.power(false)
    }
}

// ---- Device ----

/// Connected Logic Pro 16s in a steady order. Their USB port can't identify them: on a
/// USB 3 port the device moves to another bus when its firmware starts.
fn connected() -> Vec<nusb::DeviceInfo> {
    let Ok(list) = nusb::list_devices().wait() else { return vec![] };
    let mut v: Vec<_> = list.filter(|d| d.vendor_id() == VID_SALEAE && d.product_id() == PID_LOGIC_PRO_16).collect();
    v.sort_by_key(super::usb_port_key);
    v
}

fn in_boot_loader(d: &nusb::DeviceInfo) -> bool {
    d.device_version() == BCD_BOOT_LOADER
}

pub fn scan(fw_dirs: &[PathBuf]) -> Vec<DeviceInfo> {
    connected()
        .iter()
        .enumerate()
        .map(|(i, d)| {
            let needs_winusb = usb_needs_winusb_driver(d);
            let missing = !needs_winusb && !firmware_imported(fw_dirs);
            let usb3 = maybe_usb3(d);
            DeviceInfo {
                id: format!("{ID_PREFIX}{i}"),
                name: NAME.into(),
                driver: "saleae".into(),
                channels: CHANNELS,
                samplerates: supported_rates(usb3),
                default_samplerate: DEFAULT_SAMPLERATE,
                note: Some(
                    if needs_winusb {
                        "Needs Windows WinUSB driver"
                    } else if missing {
                        "firmware not imported yet"
                    } else if usb3 {
                        "16 ch to 125 MS/s · 8 to 250 · 4 to 500"
                    } else {
                        "On USB 2: 16 ch to 12.5 MS/s · 12 to 25 · 6 to 50"
                    }
                    .into(),
                ),
                missing_firmware: missing.then(|| FX3_CACHE.to_string()),
                needs_winusb_driver: needs_winusb,
                voltage_threshold: Some(VoltageThresholdSpec {
                    min: 0.6,
                    max: 1.5,
                    step: 0.1,
                    default: DEFAULT_THRESHOLD,
                    choices: Some(THRESHOLDS),
                }),
                max_samples: None,
                port_name: None,
                baud_rate: None,
                vid: None,
                pid: None,
                serial_number: None,
                paired: None,
                analog: Some(analog_spec(usb3)),
                digital_limits: Some(supported_rates(usb3).iter().map(|&r| most_digital(r, &[], 0, usb3) as u8).collect()),
            }
        })
        .collect()
}

/// The boot loader is always on USB 2, whatever the port can do.
fn maybe_usb3(d: &nusb::DeviceInfo) -> bool {
    in_boot_loader(d) || !matches!(d.speed(), Some(nusb::Speed::High | nusb::Speed::Full))
}

pub struct LogicPro16 {
    index: usize,
    fw_dirs: Vec<PathBuf>,
    threshold: f64,
    /// Channels chosen to be recorded; `None` for as many as fit.
    digital: Option<Vec<u8>>,
    analog: AnalogSettings,
    /// Channels of the coming or last capture, as a mask.
    recorded: Option<u64>,
    /// Channels the trigger looks at.
    trigger: Vec<u8>,
    notice: Option<String>,
}

impl LogicPro16 {
    pub fn new(id: &str, fw_dirs: Vec<PathBuf>) -> Result<LogicPro16, String> {
        let index = id.strip_prefix(ID_PREFIX).and_then(|i| i.parse().ok()).ok_or_else(|| format!("Bad Saleae device id {id}"))?;
        Ok(LogicPro16 { index, fw_dirs, threshold: DEFAULT_THRESHOLD, digital: None, analog: Default::default(), recorded: None, trigger: Vec::new(), notice: None })
    }

    /// What to record on this link, or why it can't be done.
    fn plan(&self, samplerate: u64, usb3: bool) -> Result<Plan, String> {
        let mhz = |r: u64| r as f64 / 1e6;
        let AnalogSettings { channels, samplerate: analog_rate, .. } = &self.analog;
        let analog_rate = if channels.is_empty() { &0 } else { analog_rate };
        if self.digital.as_ref().is_some_and(Vec::is_empty) {
            if channels.is_empty() {
                return Err(format!("No channels are on. Switch on at least one channel of {NAME}."));
            }
            if let Some(c) = self.trigger.first() {
                return Err(format!("The trigger uses D{c}, but no digital channels are on. Remove the trigger, or switch D{c} on."));
            }
            if samplerate != *analog_rate {
                return Err(format!("Without digital channels, the sample rate must be the analog one ({} MS/s).", mhz(*analog_rate)));
            }
            return Plan::new(samplerate, Some(&[]), channels, *analog_rate, usb3).ok_or_else(|| {
                format!(
                    "{NAME} can't record {} analog channels at {} MS/s{}. Lower the analog rate or use fewer channels.",
                    channels.len(),
                    mhz(*analog_rate),
                    if usb3 { "" } else { " at USB 2 speed" }
                )
            });
        }
        let most = most_digital(samplerate, channels, *analog_rate, usb3);
        if let Some(on) = self.digital.as_ref().filter(|on| most > 0 && on.len() > most) {
            return Err(format!(
                "{} digital channels are on, but {NAME} can record {most} at {} MS/s{}{}. Switch some off, or lower a sample rate.",
                on.len(),
                mhz(samplerate),
                if channels.is_empty() { "" } else { " with these analog settings" },
                if usb3 { "" } else { " on USB 2" }
            ));
        }
        let plan = Plan::new(samplerate, self.digital.as_deref(), channels, *analog_rate, usb3).ok_or_else(|| {
            let max = mhz(supported_rates(usb3).last().copied().unwrap_or(0));
            if !channels.is_empty() {
                format!(
                    "{NAME} can't record {} analog channel{} at {} MS/s next to digital at {} MS/s{}. Lower a sample rate or use fewer analog channels.",
                    channels.len(),
                    if channels.len() == 1 { "" } else { "s" },
                    mhz(*analog_rate),
                    mhz(samplerate),
                    if usb3 { "" } else { " at USB 2 speed" }
                )
            } else {
                format!("{NAME} is connected at USB 2 speed, which allows up to {max} MS/s. Choose a lower sample rate or use a USB 3 port and cable.")
            }
        })?;
        if let Some(c) = self.trigger.iter().find(|c| !plan.channels.contains(c)) {
            let recorded = name_channels(&plan.channels);
            return Err(format!("The trigger uses D{c}, but {NAME} records only {recorded} with these settings. Move the trigger, or switch D{c} on."));
        }
        Ok(plan)
    }

    fn boot(&self, dev: &nusb::Device) -> Result<(), String> {
        let file = load_firmware(&self.fw_dirs, FX3_CACHE)?;
        let image = parse_fx3(&file).ok_or_else(|| {
            format!("{FX3_CACHE} is damaged. Delete it from the firmware folder (File → Open Firmware Folder) and start a capture to import it again.")
        })?;
        let handle = super::saleae::control_handle(dev).map_err(|e| {
            if is_missing_winusb_error(&e) { missing_winusb_message(NAME) } else { format_open_error(&format!("Claiming {NAME}"), e) }
        })?;
        let write = |address: u32, data: &[u8]| {
            let request = ControlOut {
                control_type: ControlType::Vendor,
                recipient: Recipient::Device,
                request: 0xa0,
                value: address as u16,
                index: (address >> 16) as u16,
                data,
            };
            handle.control_out(request, Duration::from_secs(1)).wait()
        };
        for (address, data) in &image.sections {
            for (i, chunk) in data.chunks(4096).enumerate() {
                let at = address + (i * 4096) as u32;
                write(at, chunk).map_err(|e| format!("{NAME} firmware upload failed at 0x{at:08x}: {e}"))?;
            }
        }
        // The device may disconnect before it confirms this one.
        let _ = write(image.entry, &[]);
        Ok(())
    }

    fn open(&self, progress: &dyn Fn(&str)) -> Result<nusb::Device, String> {
        let before = connected();
        let info = before.get(self.index).ok_or_else(|| format!("{NAME} not connected"))?;
        let open_err = |e| if is_missing_winusb_error(&e) { missing_winusb_message(NAME) } else { format_open_error(&format!("Opening {NAME}"), e) };
        let dev = info.open().wait().map_err(open_err)?;
        if !in_boot_loader(info) {
            return Ok(dev);
        }
        progress("Uploading Logic Pro 16 firmware…");
        self.boot(&dev)?;
        drop(dev);
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut last = format!("{NAME} did not come back after its firmware was uploaded");
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            let started = connected().into_iter().find(|d| !in_boot_loader(d) && !before.iter().any(|b| b.id() == d.id()));
            if let Some(d) = started {
                match d.open().wait() {
                    Ok(dev) => return Ok(dev),
                    // Permissions may arrive a moment after the device does.
                    Err(e) => last = open_err(e),
                }
            }
        }
        Err(last)
    }

    /// Gets the device from any state to ready for a capture.
    fn connect(&self, progress: &dyn Fn(&str)) -> Result<(nusb::Interface, Session), String> {
        let dev = self.open(progress)?;
        let iface = dev.detach_and_claim_interface(0).wait().map_err(|e| {
            if is_missing_winusb_error(&e) { missing_winusb_message(NAME) } else { format_open_error(&format!("Claiming {NAME}"), e) }
        })?;
        let mut session = Session::open(&iface)?;
        let rev = session.revision()?;
        if rev != SUPPORTED_REV {
            return Err(format!("This {NAME} has board revision {rev}; Edgewise supports only revision {SUPPORTED_REV} so far."));
        }
        if !session.fpga_answers()? {
            session.load_fpga(&load_firmware(&self.fw_dirs, BITSTREAM_CACHE)?, progress)?;
            session.initialise()?;
        } else if session.read(&[REG_CONTROL])?[0] != 0 {
            // Left running by a program that was killed.
            session.stop()?;
        }
        if session.status()? & STATUS_READY == 0 {
            session.initialise()?;
        }
        Ok((iface, session))
    }
}

fn overflow_message(samplerate: u64) -> String {
    format!(
        "{NAME} lost samples at {} MS/s because the computer didn't read them fast enough. Try a lower sample rate, or connect it directly to a USB 3 port.",
        samplerate as f64 / 1e6
    )
}

impl Driver for LogicPro16 {
    fn channels(&self) -> usize {
        CHANNELS
    }

    fn set_voltage_threshold(&mut self, volts: f64) {
        self.threshold = volts;
    }

    fn prepare(&mut self, opts: &DeviceStart) -> Result<(), String> {
        self.digital = opts.digital.clone();
        if let Some(d) = &mut self.digital {
            d.sort_unstable();
            d.dedup();
            if let Some(c) = d.iter().find(|&&c| c as usize >= CHANNELS) {
                return Err(format!("{NAME} has no digital channel D{c}"));
            }
        }
        self.analog = opts.analog.clone().unwrap_or_default();
        self.analog.channels.sort_unstable();
        self.analog.channels.dedup();
        if let Some(c) = self.analog.channels.iter().find(|&&c| c as usize >= CHANNELS) {
            return Err(format!("{NAME} has no analog channel A{c}"));
        }
        if !self.analog.channels.is_empty() && !ANALOG_RATES.contains(&self.analog.samplerate) {
            return Err(format!("Unsupported {NAME} analog sample rate {}", self.analog.samplerate));
        }
        if let Some(t) = &self.analog.trigger {
            if !self.analog.channels.contains(&t.channel) {
                return Err(format!("The trigger uses A{}, which isn't recorded as analog. Switch it on, or remove the trigger.", t.channel));
            }
            if !(t.level.abs() <= MAX_TRIGGER_V) {
                return Err(format!("The trigger level has to be between -{MAX_TRIGGER_V} and {MAX_TRIGGER_V} V."));
            }
            if !opts.trigger.is_empty() || opts.pulse_trigger.is_some() {
                return Err(format!("{NAME} can trigger on an analog level or on digital channels, not both."));
            }
        }
        self.trigger = opts.trigger.iter().map(|t| t.channel).chain(opts.pulse_trigger.iter().map(|p| p.channel)).collect();
        // Checked again once the firmware runs and the link's speed is certain.
        let usb3 = connected().get(self.index).is_none_or(maybe_usb3);
        let plan = self.plan(opts.samplerate, usb3)?;
        self.recorded = Some(plan.mask());
        Ok(())
    }

    fn analog_channels(&self) -> Vec<String> {
        self.analog.channels.iter().map(|c| format!("A{c}")).collect()
    }

    fn analog_samplerate(&self) -> Option<u64> {
        (!self.analog.channels.is_empty()).then_some(self.analog.samplerate)
    }

    fn recorded(&self) -> Option<u64> {
        self.recorded
    }

    fn notice(&self) -> Option<String> {
        self.notice.clone()
    }

    fn acquire(
        &mut self,
        samplerate: u64,
        sink: &mut dyn FnMut(&[u8]) -> bool,
        stop: &AtomicBool,
        progress: &dyn Fn(&str),
    ) -> Result<(), String> {
        self.acquire_mixed(samplerate, sink, &mut |_, _| {}, stop, progress)
    }

    fn acquire_mixed(
        &mut self,
        samplerate: u64,
        sink: &mut dyn FnMut(&[u8]) -> bool,
        analog_sink: &mut dyn FnMut(usize, &[f32]),
        stop: &AtomicBool,
        progress: &dyn Fn(&str),
    ) -> Result<(), String> {
        self.notice = None;
        let (iface, mut session) = self.connect(progress)?;
        let mut data = iface.endpoint::<Bulk, In>(EP_DATA_IN).map_err(|e| format!("Opening {NAME} data endpoint: {e}"))?;
        let usb3 = data.max_packet_size() >= 1024;
        let plan = self.plan(samplerate, usb3)?;
        self.recorded = Some(plan.mask());
        let regs = capture_registers(&plan, self.threshold)?;
        let corrections = if plan.analog.is_empty() {
            None
        } else {
            let found = corrections(session.serial()?, plan.analog_rate, &plan.analog);
            if found.is_none() {
                self.notice = Some(NOT_CALIBRATED.into());
            }
            Some(found.unwrap_or_else(|| vec![Correction::nominal(); plan.analog.len()]))
        };

        session.power(true)?;
        let status = session.status()?;
        if status & STATUS_READY == 0 {
            return Err(format!("{NAME} isn't ready (status 0x{status:02x}). Unplug it, plug it back in and try again."));
        }
        session.write(&regs)?;
        let (addresses, want): (Vec<u8>, Vec<u8>) = regs.iter().copied().unzip();
        let got = session.read(&addresses)?;
        if got != want {
            return Err(format!("{NAME} didn't accept the capture settings: wrote {want:02x?}, read {got:02x?}"));
        }
        // Without this the device can hang after an earlier overflow.
        data.clear_halt().wait().map_err(|e| format!("Resetting {NAME} data endpoint: {e}"))?;
        session.expect(&[CMD_ARM], &[7, 0])?;
        let (size, count, stall) = transfer_params(plan.bytes_per_s());
        for _ in 0..count {
            data.submit(Buffer::new(size));
        }
        // Switching the front end on makes a short false pulse on the inputs.
        std::thread::sleep(Duration::from_millis(5));
        session.write(&[(REG_CONTROL, 1)])?;
        progress("");

        // The data has no counters, so only the status register tells of lost samples.
        // Look at it now and then, and before reading stops, as the buffer always
        // overflows between then and the stop command.
        let mut problem = None;
        let mut checked = Instant::now();
        let mut checked_sink = |samples: &[u8]| {
            let more = sink(samples);
            if !more || checked.elapsed() >= Duration::from_millis(100) {
                checked = Instant::now();
                match session.status() {
                    Ok(s) if s & STATUS_OVERFLOW == 0 => {}
                    Ok(_) => problem = Some(overflow_message(samplerate)),
                    Err(e) => problem = Some(e),
                }
            }
            more && problem.is_none()
        };
        // The stall message counts samples as if all data were digital.
        let sample_bits = (plan.bytes_per_s() * 8 / samplerate) as usize;
        let result = match corrections {
            None => {
                let mut unpacker = FrameUnpacker::new(&plan, None);
                stream_bulk_in(data, size, sample_bits, &mut unpacker, stall, 64, &mut checked_sink, stop)
            }
            Some(c) => {
                let mut pipeline = MixedPipeline::new(&plan, &c);
                let mut more = true;
                let mut store = |raw: &[u8]| {
                    more = pipeline.push(raw, &mut checked_sink, analog_sink);
                    more
                };
                let result = stream_bulk_in(data, size, sample_bits, &mut Raw, stall, 64, &mut store, stop);
                if more {
                    pipeline.push(&[], &mut checked_sink, analog_sink);
                }
                result
            }
        };
        // A full buffer also stops the data altogether.
        let result = match (problem, result) {
            (Some(p), _) => Err(p),
            (None, Err(e)) if session.status().is_ok_and(|s| s & STATUS_OVERFLOW != 0) => {
                Err(format!("{} ({e})", overflow_message(samplerate)))
            }
            (None, r) => r,
        };
        let _ = session.stop();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::StartOptions;
    use crate::trigger::TriggerTerm;

    fn fx3(sections: &[(u32, &[u8])], entry: u32) -> Vec<u8> {
        let mut out = FX3_MAGIC.to_vec();
        let mut sum = 0u32;
        for (address, data) in sections {
            out.extend(((data.len() / 4) as u32).to_le_bytes());
            out.extend(address.to_le_bytes());
            out.extend_from_slice(data);
            sum = data.chunks(4).fold(sum, |s, w| s.wrapping_add(u32::from_le_bytes(w.try_into().unwrap())));
        }
        out.extend(0u32.to_le_bytes());
        out.extend(entry.to_le_bytes());
        out.extend(sum.to_le_bytes());
        out
    }

    #[test]
    fn finds_the_pro_16_image_and_rejects_damage() {
        let pro8 = fx3(&[(0x100, &[0xa9, 0x21, 0x05, 0x10])], 0x4000_e020);
        let pro16 = fx3(&[(0x100, &[1, 2, 3, 4]), (0x4000_3000, &[0, 0, 0xa9, 0x21, 0x06, 0x10, 0xff, 0xff])], 0x4000_e020);
        let library = [b"junk CY\x1c\xb0 junk".as_slice(), &pro8, &pro16, b"more"].concat();
        let found = find_fx3_image(&library).unwrap();
        assert_eq!(found, pro16);
        let image = parse_fx3(found).unwrap();
        assert_eq!((image.entry, image.len, image.sections.len()), (0x4000_e020, pro16.len(), 2));
        assert_eq!(image.sections[1].0, 0x4000_3000);

        let mut bad = pro16.clone();
        bad[13] ^= 1;
        assert_eq!(parse_fx3(&bad), None);
        assert_eq!(parse_fx3(&pro16[..pro16.len() - 1]), None);
        assert_eq!(find_fx3_image(&pro8), None);
    }

    #[test]
    fn finds_the_revision_10_bitstream() {
        let file = |part: &str, body: &[u8]| {
            let header = format!("Design name: Logic_Pro16_Top_ADS528x_lse_impl1.ncd\0Part: {part}\0");
            [LATTICE_MAGIC, header.as_bytes(), body, LATTICE_TAIL].concat()
        };
        let (other, wanted) = (file("LFE5UM-25F-8CSFBGA285", &[1; 600]), file("LFE5U-45F-7CSFBGA285", &[2; 700]));
        assert_eq!(find_bitstream(&[other.clone(), wanted.clone(), vec![0; 40]].concat()), Some(wanted.as_slice()));
        assert_eq!(find_bitstream(&other), None);
    }

    #[test]
    fn packets_match_the_documented_session() {
        assert_eq!(packet(&[CMD_PING, 0x55]), [0x00, 0x7d, 0x55]);
        assert_eq!(packet(&[CMD_FPGA_UPLOAD, 0xfc, 0x03])[..4], [0x08, 0x7f, 0xfc, 0x03]);
        // The state sent is XORed with 0x8e354b24.
        assert_eq!(u32::from_le_bytes(RESEED_TO_ZERO[1..].try_into().unwrap()) ^ 0x8e35_4b24, 0);
    }

    fn digital(samplerate: u64, channels: usize) -> Plan {
        Plan { samplerate, thin: 1, channels: (0..channels as u8).collect(), analog: vec![], analog_rate: 0, digital_blocks: 1, analog_blocks: 1 }
    }

    #[test]
    fn analog_takes_room_from_digital() {
        let all: Vec<u8> = (0..16).collect();
        let at = |mhz: f64, n: usize, a: f64, usb3| Plan::new((mhz * 1e6) as u64, None, &all[..n], (a * 1e6) as u64, usb3).map(|p| p.channels.len());
        assert_eq!(at(100.0, 4, 12.5, true), Some(16)); // exactly the link's limit
        assert_eq!(at(125.0, 4, 12.5, true), Some(12));
        assert_eq!(at(500.0, 1, 50.0, true), Some(3));
        assert_eq!(at(50.0, 16, 6.25, true), Some(16));
        assert_eq!(at(50.0, 16, 12.5, true), None);
        assert_eq!(at(6.25, 1, 12.5, true), Some(16)); // analog faster than digital
        assert_eq!(at(1.0, 3, 50.0, true), Some(16));
        assert_eq!(at(1.0, 16, 6.25, true), Some(16));
        assert_eq!(at(1.0, 4, 50.0, true), None);
        assert_eq!(at(500.0, 1, 0.78125, true), Some(1)); // 160 words per channel in a frame
        assert_eq!(at(6.25, 8, 3.125, false), None);
        assert_eq!(at(6.25, 4, 3.125, false), Some(16));
        let spec = analog_spec(true);
        let rate = SAMPLERATES.iter().position(|&r| r == 500_000_000).unwrap();
        assert_eq!(spec.digital[5][0][rate], 3);
        assert_eq!(spec.alone, [16, 16, 16, 16, 14, 3]);
        assert_eq!(analog_spec(false).alone, [16, 16, 8, 4, 2, 0]);
        // Every digital rate goes with every analog one.
        assert!(spec.digital.iter().all(|counts| counts[0].iter().all(|&n| n > 0)));
        assert_eq!((spec.digital.len(), spec.digital[0].len(), spec.digital[0][0].len()), (6, 16, SAMPLERATES.len()));
    }

    #[test]
    fn analog_registers_match_the_documented_frame() {
        let plan = Plan::new(6_250_000, Some(&[0, 1, 8]), &[3, 10], 1_562_500, true).unwrap();
        let regs = capture_registers(&plan, 1.5).unwrap();
        let get = |reg| regs.iter().find(|r| r.0 == reg).unwrap().1;
        assert_eq!([0x0e, 0x0d, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x1b].map(get), [3, 6, 0x03, 0x01, 0x08, 0x04, 32, 0]);
        let p = Plan::new(6_250_000, None, &[3, 10], 1_562_500, true).unwrap();
        assert_eq!((p.digital_blocks, p.analog_blocks), (1, 1));
        let fast = Plan::new(50_000_000, None, &[0], 50_000_000, true).unwrap();
        let regs = capture_registers(&fast, 1.5).unwrap();
        assert_eq!(regs.iter().find(|r| r.0 == 0x0a).unwrap().1, 0);
        assert_eq!((fast.digital_blocks, fast.analog_blocks), (1, 4));
    }

    #[test]
    fn mixed_frames_line_up_in_time() {
        // Digital sample t is the low bits of t; analog sample i of channel k holds a code
        // that tells i and k apart.
        for (rate, analog_rate, inputs) in [
            (6_250_000u64, 1_562_500u64, vec![3u8, 10]),
            (20_000_000, 12_500_000, vec![0]),
            (12_500_000, 12_500_000, vec![0, 1, 2, 5, 15]),
            (50_000_000, 6_250_000, (0..16).collect()),
            (12_500_000, 50_000_000, vec![0]),
            (1_000_000, 50_000_000, vec![0, 1]),
            (1_000_000, 6_250_000, (0..16).collect()),
            (0, 50_000_000, vec![0, 1, 2]),
            (0, 781_250, (0..16).collect()),
        ] {
            let on: Option<&[u8]> = if rate == 0 { Some(&[]) } else { None };
            let plan = Plan::new(if rate == 0 { analog_rate } else { rate }, on, &inputs, analog_rate, true).unwrap();
            let code = |i: usize, k: usize| ((i * 5 + k * 300) % 4096) as i32 - 2048;
            let frames = 200;
            let mut bytes = Vec::new();
            for f in 0..frames {
                for b in 0..plan.digital_blocks {
                    for c in 0..plan.channels.len() {
                        let t0 = (f * plan.digital_blocks + b) * 32;
                        let word = (0..32).fold(0u32, |w, k| w << 1 | ((t0 + k) >> c & 1) as u32);
                        bytes.extend(word.to_le_bytes());
                    }
                }
                for b in 0..plan.analog_blocks {
                    for k in 0..inputs.len() {
                        let i0 = (f * plan.analog_blocks + b) * 8;
                        let v = (0..8).fold(0u128, |v, j| v | ((code(i0 + j, k) & 0xfff) as u128) << (12 * j));
                        bytes.extend(&v.to_le_bytes()[..12]);
                    }
                }
            }
            for chunk in [5, 1000, bytes.len()] {
                let mut analog = vec![Vec::new(); inputs.len()];
                let mut nominal = Correction::nominal();
                nominal.settle = 20;
                let fix = vec![nominal; inputs.len()];
                let mut u = MixedPipeline::new(&plan, &fix);
                let mut out = Vec::new();
                for c in bytes.chunks(chunk).chain([&[][..]]) {
                    let mut sink = |d: &[u8]| {
                        out.extend_from_slice(d);
                        true
                    };
                    assert!(u.push(c, &mut sink, &mut |ch, v| analog[ch].extend_from_slice(v)));
                }
                let times: Vec<u16> = out.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
                let extra = plan.analog_delay();
                let (first, start) = plan.start(20);
                let (first, start) = (first as usize, start as f64);
                let blocks = if on.is_some() { plan.analog_blocks as f64 / 4.0 } else { plan.digital_blocks as f64 };
                let mask = plan.mask() as usize;
                assert!(times.iter().enumerate().all(|(i, &t)| t as usize == (start as usize + i * plan.thin) & mask));
                for (k, got) in analog.iter().enumerate() {
                    // Analog for all the digital samples handed out has arrived.
                    assert!(got.len() as f64 * plan.step() >= ((times.len() - 1) * plan.thin) as f64, "{} {}", got.len(), times.len());
                    assert!((times.len() * plan.thin) as f64 > frames as f64 * blocks * 32.0 - start - extra.max(0.0) - 3.0);
                    for (j, v) in got.iter().enumerate() {
                        let want = -10.6 + (code(first + j, k) + 2048) as f32 / 4095.0 * 21.2;
                        assert!((v - want).abs() < 1e-3, "channel {k} sample {j}: {v} {want}");
                    }
                }
            }
        }
    }

    #[test]
    #[ignore]
    fn analog_unpacking_speed() {
        for (rate, analog_rate, n) in [(50_000_000u64, 50_000_000u64, 3u8), (50_000_000, 6_250_000, 16), (500_000_000, 50_000_000, 1), (100_000_000, 12_500_000, 4)] {
            let plan = Plan::new(rate, None, &(0..n).collect::<Vec<_>>(), analog_rate, true).unwrap();
            let data = vec![0x5a; 512 * 1024];
            let mut sum = 0.0;
            let mut u = MixedPipeline::new(&plan, &vec![Correction::nominal(); n as usize]);
            let t0 = Instant::now();
            for _ in 0..1000 {
                u.push(&data, &mut |d| d.len() > 1, &mut |_, v| sum += v[0]);
            }
            let real = 1000.0 * data.len() as f64 / plan.bytes_per_s() as f64;
            eprintln!("{} MB/s: {:.0}% of one core", plan.bytes_per_s() / 1_000_000, t0.elapsed().as_secs_f64() / real * 100.0);
        }
    }

    #[test]
    fn a_trigger_on_an_unrecorded_channel_is_refused() {
        let mut d = LogicPro16::new(&format!("{ID_PREFIX}99"), vec![]).unwrap();
        d.trigger = vec![3, 9];
        assert!(d.plan(125_000_000, true).is_ok());
        let e = d.plan(250_000_000, true).unwrap_err();
        assert!(e.contains("D9") && e.contains("D0 to D7"), "{e}");
        d.digital = Some(vec![3, 9]);
        assert_eq!(d.plan(500_000_000, true).unwrap().channels, [3, 9]);
        d.digital = Some(vec![0, 1, 2, 9]);
        let e = d.plan(500_000_000, true).unwrap_err();
        assert!(e.contains("D3") && e.contains("only D0 to D2, D9 "), "{e}");
    }

    #[test]
    fn analog_triggers_are_checked_before_the_capture() {
        let mut d = LogicPro16::new(&format!("{ID_PREFIX}99"), vec![]).unwrap();
        let mut start = |channel: u8, level: f64, digital: &[TriggerTerm]| {
            let mut opts: DeviceStart = serde_json::from_value(serde_json::json!({
                "name": "",
                "deviceId": "", "samplerate": 1_000_000,
                "analog": {"channels": [4], "samplerate": 6_250_000, "trigger": {"channel": channel, "rising": true, "level": 0}},
            }))
            .unwrap();
            opts.analog.as_mut().unwrap().trigger.as_mut().unwrap().level = level;
            opts.trigger = digital.to_vec();
            d.prepare(&opts)
        };
        assert_eq!(start(4, 1.5, &[]), Ok(()));
        assert!(start(5, 1.5, &[]).unwrap_err().contains("A5"));
        assert!(start(4, -12.0, &[]).unwrap_err().contains("between -10 and 10 V"));
        assert!(start(4, f64::NAN, &[]).is_err());
        let digital = [TriggerTerm { channel: 0, condition: crate::trigger::Condition::Rising }];
        assert!(start(4, 1.5, &digital).unwrap_err().contains("not both"));
    }

    /// Needs the square waves of 2 and 10 kHz on inputs 4 and 12.
    #[test]
    #[ignore]
    fn live_analog_trigger() {
        let mut failed = 0;
        for (rate, on, analog, analog_rate, channel, rising, level, limit) in [
            (50_000_000u64, vec![4u8, 12], vec![4u8, 12], 50_000_000u64, 12usize, true, 1.5, true),
            (500_000_000, vec![4, 12], vec![4], 6_250_000, 4, false, 2.5, true),
            (1_000_000, vec![4, 12], vec![4, 12], 50_000_000, 4, true, 4.0, true),
            (125_000_000, vec![4, 12], vec![4], 781_250, 4, true, 1.5, true),
            (6_250_000, vec![], (0..16).collect(), 6_250_000, 12, false, 1.0, true),
            (50_000_000, vec![], vec![4], 50_000_000, 4, true, 1.5, true),
            (12_500_000, vec![4], vec![4], 12_500_000, 4, true, 1.5, false),
            (12_500_000, vec![4], vec![4], 12_500_000, 4, true, 8.0, true),
        ] {
            let (on, analog, channel) = (rewire(&on), rewire(&analog), rewire(&[channel as u8])[0] as usize);
            let fires = level < 6.0;
            for round in 0..if fires { 3 } else { 1 } {
                let engine = crate::engine::Engine::new();
                engine.set_firmware_dirs(hardware_fw());
                let opts: StartOptions = serde_json::from_value(serde_json::json!({
                    "deviceId": format!("{ID_PREFIX}0"), "samplerate": rate, "sampleLimit": if limit { rate / 20 } else { 0 }, "digital": on,
                    "pretrigger": 0.25, "pretriggerTime": 0.02,
                    "analog": {"channels": analog, "samplerate": analog_rate, "trigger": {"channel": channel, "rising": rising, "level": level}},
                }))
                .unwrap();
                engine.start(opts).unwrap();
                let t0 = Instant::now();
                while !matches!(engine.status().state, crate::engine::AcqState::Done | crate::engine::AcqState::Error)
                    && t0.elapsed().as_secs_f64() < if limit && fires { 10.0 } else { 1.5 }
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let state = engine.status().state;
                engine.stop();
                let (st, snap) = (engine.status(), engine.snapshot());
                let k = analog.iter().position(|&c| c as usize == channel).unwrap();
                if !fires {
                    eprintln!("level {level}: {state:?}, {} samples", st.samples);
                    failed += (state != crate::engine::AcqState::Waiting || st.samples != 0) as usize;
                    continue;
                }
                let Some(at) = st.trigger else {
                    eprintln!("no trigger: {:?} {}", st.state, st.message);
                    failed += 1;
                    continue;
                };
                let timing = snap.analog.timing();
                let i = ((at as f64 - timing.offset) / timing.step).round() as u64;
                // Two samples of the slower side either way.
                let w = (2.0 / timing.step).ceil().max(2.0) as u64;
                let v = snap.analog.samples(k, i.saturating_sub(w), 2 * w + 1);
                let v = [0, 1, 2, 3, 4].map(|n| v[n * (v.len() - 1) / 4]);
                let up = v[4] > v[0];
                // The nearest edge of the same signal seen as digital.
                let lag = on.contains(&(channel as u8)).then(|| {
                    let from = at.saturating_sub(rate / 25_000);
                    std::iter::successors(snap.next_change(1 << channel, from), |&p| snap.next_change(1 << channel, p))
                        .take(3)
                        .map(|p| (p as f64 - at as f64) * 1e9 / rate as f64)
                        .min_by(|a, b| a.abs().total_cmp(&b.abs()))
                        .unwrap()
                });
                let worst = 1.2e9 / rate.min(analog_rate) as f64 + 100.0;
                let ok = v[0].min(v[4]) < level as f32 && v[0].max(v[4]) > level as f32 && up == rising && lag.is_none_or(|l| l.abs() < worst)
                    && (!limit || (st.samples == rate / 20 && at <= rate / 80)) && st.message.is_empty();
                failed += !ok as usize;
                eprintln!("{} + {} MS/s, A{channel} {} {level} V, round {round}: ok {ok}, at {at} of {}, volts around it {v:.2?}, digital edge {lag:.0?} ns later",
                    rate as f64 / 1e6, analog_rate as f64 / 1e6, if rising { "up" } else { "down" }, st.samples);
            }
        }
        assert_eq!(failed, 0);
    }

    #[test]
    fn chosen_channels_are_recorded_or_refused() {
        let mut d = LogicPro16::new(&format!("{ID_PREFIX}99"), vec![]).unwrap();
        let mut plan = |on: &[u8], rate, usb3| {
            d.digital = Some(on.to_vec());
            d.plan(rate, usb3).map(|p| p.mask())
        };
        assert_eq!(plan(&[0, 4, 8, 12], 500_000_000, true), Ok(0x1111));
        assert_eq!(plan(&[0, 4, 8, 12, 15], 250_000_000, true), Ok(0x9111));
        let e = plan(&[0, 4, 8, 12, 15], 500_000_000, true).unwrap_err();
        assert!(e.starts_with("5 digital channels are on") && e.contains("can record 4 at 500 MS/s."), "{e}");
        assert!(plan(&[0, 4], 250_000_000, false).unwrap_err().contains("USB 2"));
        assert!(plan(&[], 1_000_000, true).unwrap_err().contains("at least one"));
        d.analog = AnalogSettings { channels: vec![4], samplerate: 50_000_000, trigger: None, scope: vec![] };
        d.digital = Some(vec![]);
        assert_eq!(d.plan(50_000_000, true).map(|p| (p.mask(), p.digital_words(), p.analog_words())), Ok((0, 0, 3)));
        assert!(d.plan(1_000_000, true).is_err());
        assert!(d.plan(50_000_000, false).unwrap_err().contains("USB 2"));
        d.trigger = vec![3];
        assert!(d.plan(50_000_000, true).unwrap_err().contains("D3"));
        let mut d = LogicPro16::new(&format!("{ID_PREFIX}99"), vec![]).unwrap();
        let mut plan = |on: &[u8], rate, usb3| {
            d.digital = Some(on.to_vec());
            d.plan(rate, usb3).map(|p| p.mask())
        };
        assert!(plan(&[0], 500_000_000, false).unwrap_err().contains("allows up to 250 MS/s"));
    }

    #[test]
    fn channels_fit_the_link() {
        let at = |mhz: f64, usb3| Plan::new((mhz * 1e6) as u64, None, &[], 0, usb3).map(|p| p.channels.len());
        assert_eq!([125.0, 250.0, 500.0].map(|r| at(r, true)), [Some(16), Some(8), Some(4)]);
        assert_eq!([12.5, 25.0, 50.0, 125.0, 250.0, 500.0].map(|r| at(r, false)), [Some(16), Some(12), Some(6), Some(2), Some(1), None]);
        assert_eq!(supported_rates(true).last(), Some(&500_000_000));
        assert_eq!(supported_rates(false).last(), Some(&250_000_000));
        assert_eq!(at(DEFAULT_SAMPLERATE as f64 / 1e6, false), Some(16));
    }

    #[test]
    fn registers_follow_rate_channels_and_threshold() {
        let get = |rate, ch, volts, reg| capture_registers(&digital(rate, ch), volts).unwrap().iter().find(|r| r.0 == reg).unwrap().1;
        // (rate, channels) -> divider low, high-speed mode, words per frame, pacing
        for (rate, ch, want) in [
            (500_000_000, 4, [0, 0, 4, 2]),
            (250_000_000, 8, [0, 1, 8, 2]),
            (125_000_000, 16, [0, 2, 16, 2]),
            (100_000_000, 16, [1, 0, 16, 2]),
            (12_500_000, 16, [8, 0, 16, 16]),
            (1_000_000, 16, [100, 0, 16, 200]),
        ] {
            assert_eq!([0x0b, 0x1a, 0x0e, 0x14].map(|r| get(rate, ch, 1.5, r)), want, "{rate}");
        }
        assert_eq!([0x06, 0x07].map(|r| get(1_000_000, 16, 1.5, r)), [0xff, 0xff]);
        assert_eq!([0x06, 0x07].map(|r| get(250_000_000, 8, 1.5, r)), [0xff, 0x00]);
        assert_eq!([0.6, 0.9, 1.5, 0.0, 5.0].map(|v| get(1_000_000, 16, v, 0x12)), [1, 2, 4, 1, 4]);
        assert!(capture_registers(&digital(3_000_000, 16), 1.5).is_err());
        assert!(capture_registers(&digital(500_000, 16), 1.5).is_err());
        for &r in SAMPLERATES {
            let n = BASE_CLOCK_HZ / r;
            assert!(BASE_CLOCK_HZ % r == 0 && (matches!(n, 1 | 2 | 4) || n % 5 == 0), "{r}");
        }
    }

    #[test]
    fn transfers_stay_within_the_linux_limit() {
        for bytes_per_s in [12_500, 200_000, 25_000_000, 250_000_000] {
            let (size, count, _) = transfer_params(bytes_per_s);
            assert!(size % 16_384 == 0 && size * count < 16_000_000, "{bytes_per_s}: {size} x {count}");
        }
    }

    #[test]
    fn unpacks_frames_split_anywhere() {
        for set in [vec![0u8], vec![7], vec![1, 4, 9], vec![0, 4, 8, 12, 15], (0..12).collect(), (0..16).collect()] {
            let channels = set.len();
            let mut seed = 1u32;
            let words: Vec<u32> = (0..channels * 5)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    seed
                })
                .collect();
            let want: Vec<u8> = words
                .chunks(channels)
                .flat_map(|f| (0..32).map({
                    let set = &set;
                    move |t| f.iter().zip(set).fold(0u16, |s, (w, &c)| s | (((w >> (31 - t)) & 1) as u16) << c)
                }))
                .flat_map(u16::to_le_bytes)
                .collect();
            let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
            for step in [1, 3, 4, 7, 64, bytes.len()] {
                let mut u = FrameUnpacker::new(&Plan { channels: set.clone(), ..digital(1_000_000, 1) }, None);
                let got: Vec<u8> = bytes.chunks(step).flat_map(|c| u.push(c).to_vec()).collect();
                assert_eq!(got, want, "channels {set:?}, {step} bytes at a time");
            }
        }
    }

    // Run by hand with a Logic Pro 16 connected, Logic 2 closed and PRO16_FW set to a
    // folder with its imported firmware (or PRO16_LOGIC2 to a Logic 2 to import from).

    /// Square waves on the inputs, as (input, Hz). PRO16_SIGNALS=1:2000,0:1000 is for other wiring:
    /// its inputs then take the places of 4, 12, 0 and 8 in the tests, in this order.
    fn wired() -> Vec<(u8, u64)> {
        let Ok(list) = std::env::var("PRO16_SIGNALS") else { return vec![(4, 2000), (12, 10_000), (0, 1000), (8, 5000)] };
        list.split(',').map(|s| s.split_once(':').map(|(c, hz)| (c.parse().unwrap(), hz.parse().unwrap())).expect("input:Hz")).collect()
    }

    fn rewire(channels: &[u8]) -> Vec<u8> {
        let mut to: Vec<u8> = (0..CHANNELS as u8).collect();
        for (place, (input, _)) in [4, 12, 0, 8].into_iter().zip(wired()) {
            let i = to.iter().position(|&c| c == input).unwrap();
            to.swap(place, i);
        }
        let mut v: Vec<u8> = channels.iter().map(|&c| to[c as usize]).collect();
        v.sort_unstable();
        v
    }

    fn hardware_fw() -> Vec<PathBuf> {
        let dirs = vec![PathBuf::from(std::env::var("PRO16_FW").expect("set PRO16_FW"))];
        if let Ok(src) = std::env::var("PRO16_LOGIC2") {
            assert_eq!(import_from_logic2(&dirs, Some(Path::new(&src))), Ok(2));
        }
        dirs
    }

    #[test]
    #[ignore]
    fn live_capture() {
        let rates = std::env::var("PRO16_RATES").unwrap_or("1000000,12500000".into());
        let seconds: f64 = std::env::var("PRO16_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(1.0);
        let mut drv = LogicPro16::new(&format!("{ID_PREFIX}0"), hardware_fw()).unwrap();
        let mut failed = false;
        for rate in rates.split(',').map(|r| r.parse::<u64>().unwrap()) {
            let want = (rate as f64 * seconds) as u64;
            let (mut total, mut first, mut high, mut edges, mut prev) = (0u64, None, [0u64; 16], [0u64; 16], None::<u16>);
            let t0 = Instant::now();
            let res = drv.acquire(
                rate,
                &mut |d| {
                    first.get_or_insert((Instant::now(), d.len() as u64 / 2));
                    total += d.len() as u64 / 2;
                    // Statistics on a part of the data, so they don't slow down reading.
                    for s in d.chunks_exact(2).take(4096).map(|b| u16::from_le_bytes([b[0], b[1]])) {
                        for c in 0..16 {
                            high[c] += (s >> c & 1) as u64;
                            edges[c] += prev.is_some_and(|p| (p ^ s) >> c & 1 == 1) as u64;
                        }
                        prev = Some(s);
                    }
                    total < want
                },
                &AtomicBool::new(false),
                &|m| {
                    if m.ends_with("firmware…") || m.contains("(0%)") {
                        eprintln!("  {m}")
                    }
                },
            );
            let (t1, n1) = first.unwrap_or((t0, 0));
            eprintln!(
                "{rate:>9} S/s: {res:?}, {total} samples, set up in {:?}, measured {:.4} MS/s\n  high {high:?}\n  edges {edges:?}",
                t1 - t0,
                (total - n1) as f64 / t1.elapsed().as_secs_f64() / 1e6
            );
            failed |= res.is_err();
        }
        eprintln!("{:#?}", scan(&hardware_fw()).iter().map(|d| (&d.id, &d.note)).collect::<Vec<_>>());
        assert!(!failed);
    }

    /// The highest loads, through the engine, so storing the samples has to keep up too.
    #[test]
    #[ignore]
    fn live_analog_load() {
        let mut failed = Vec::new();
        for (rate, analog_rate, n) in [
            (50_000_000u64, 6_250_000u64, 16u8),
            (50_000_000, 50_000_000, 2),
            (50_000_000, 50_000_000, 3),
            (500_000_000, 50_000_000, 1),
            (100_000_000, 12_500_000, 4),
            (12_500_000, 12_500_000, 10),
        ] {
            let engine = crate::engine::Engine::new();
            engine.set_firmware_dirs(hardware_fw());
            let opts: StartOptions = serde_json::from_value(serde_json::json!({
                "deviceId": format!("{ID_PREFIX}0"), "samplerate": rate, "sampleLimit": rate * 3,
                "analog": {"channels": (0..n).collect::<Vec<_>>(), "samplerate": analog_rate},
            }))
            .unwrap();
            engine.start(opts).unwrap();
            let t0 = Instant::now();
            while !matches!(engine.status().state, crate::engine::AcqState::Done | crate::engine::AcqState::Error) && t0.elapsed().as_secs() < 15 {
                std::thread::sleep(Duration::from_millis(50));
            }
            engine.stop();
            let st = engine.status();
            eprintln!("{} + {n} x {} MS/s: {:?} {} {} samples, analog {:?}, {:?} notice {:?}", rate / 1_000_000, analog_rate as f64 / 1e6,
                st.state, st.message, st.samples, st.analog_channels.iter().map(|a| a.samples).min(), t0.elapsed(), st.notice);
            if st.state != crate::engine::AcqState::Done {
                failed.push((rate, analog_rate, n));
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    /// Needs square waves of 1, 2, 5 and 10 kHz on inputs 0, 4, 8 and 12.
    #[test]
    #[ignore]
    fn live_channel_choice() {
        let seconds: u64 = std::env::var("PRO16_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(3);
        let wired = wired();
        let mut failed = Vec::new();
        for (rate, on, analog, analog_rate) in [
            (500_000_000u64, vec![0u8, 4, 8, 12], vec![], 0u64),
            (500_000_000, vec![12], vec![], 0),
            (250_000_000, vec![0, 3, 4, 8, 12], vec![], 0),
            (250_000_000, vec![0, 2, 4, 6, 8, 10, 12, 15], vec![], 0),
            (125_000_000, (0..16).collect(), vec![], 0),
            (100_000_000, vec![1, 4, 9], vec![], 0),
            (500_000_000, vec![0, 8, 12], vec![4u8], 50_000_000),
            (125_000_000, (4..16).collect(), vec![0, 4, 8, 12], 12_500_000),
            (50_000_000, vec![4, 7, 12], vec![0, 8], 6_250_000),
        ] {
            let (on, analog) = (rewire(&on), rewire(&analog));
            let engine = crate::engine::Engine::new();
            engine.set_firmware_dirs(hardware_fw());
            let opts: StartOptions = serde_json::from_value(serde_json::json!({
                "deviceId": format!("{ID_PREFIX}0"), "samplerate": rate, "sampleLimit": rate * seconds, "digital": on,
                "analog": {"channels": analog, "samplerate": analog_rate},
            }))
            .unwrap();
            engine.start(opts).unwrap();
            let t0 = Instant::now();
            while !matches!(engine.status().state, crate::engine::AcqState::Done | crate::engine::AcqState::Error) && t0.elapsed().as_secs() < 15 {
                std::thread::sleep(Duration::from_millis(50));
            }
            engine.stop();
            let (st, snap) = (engine.status(), engine.snapshot());
            let edges: Vec<u64> = (0..CHANNELS)
                .map(|c| std::iter::successors(snap.next_change(1 << c, 0), |&p| snap.next_change(1 << c, p)).count() as u64)
                .collect();
            let right = edges.iter().enumerate().all(|(c, &n)| {
                let hz = wired.iter().find(|w| w.0 as usize == c && on.contains(&w.0)).map_or(0, |w| w.1);
                n.abs_diff(2 * hz * seconds) <= 2 + hz * seconds / 1000
            });
            let recorded = st.recorded.clone().unwrap_or_else(|| (0..16).collect());
            eprintln!("{} MS/s {on:?} + {analog:?} at {}: {:?} {} edges {edges:?}", rate / 1_000_000, analog_rate as f64 / 1e6, st.state, st.message);
            if st.state != crate::engine::AcqState::Done || !right || recorded != on || st.samples != rate * seconds {
                failed.push((rate, on));
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    /// Analog alone, and faster than digital. Needs the square waves too.
    #[test]
    #[ignore]
    fn live_separate_rates() {
        let wired = wired();
        let mut failed = Vec::new();
        for (rate, on, analog, analog_rate) in [
            (50_000_000u64, vec![], vec![4u8], 50_000_000u64),
            (50_000_000, vec![], vec![0, 8, 12], 50_000_000),
            (12_500_000, vec![], (0..14).collect(), 12_500_000),
            (6_250_000, vec![], (0..16).collect(), 6_250_000),
            (781_250, vec![], vec![0, 4, 8, 12], 781_250),
            (1_000_000, vec![0u8, 4], vec![0, 4], 50_000_000),
            (2_500_000, vec![0, 4, 12], vec![4, 12], 50_000_000),
            (12_500_000, vec![0, 4, 8, 12], vec![0, 12], 50_000_000),
            (25_000_000, (0..16).collect(), vec![4], 50_000_000),
            (1_000_000, (0..16).collect(), (0..16).collect(), 6_250_000),
            (6_250_000, (0..8).collect(), (0..14).collect(), 12_500_000),
            (1_000_000, vec![0, 4, 8, 12], vec![0, 4, 8, 12], 1_562_500),
        ] {
            let (on, analog) = (rewire(&on), rewire(&analog));
            let engine = crate::engine::Engine::new();
            engine.set_firmware_dirs(hardware_fw());
            let opts: StartOptions = serde_json::from_value(serde_json::json!({
                "deviceId": format!("{ID_PREFIX}0"), "samplerate": rate, "sampleLimit": rate * 3, "digital": on,
                "analog": {"channels": analog, "samplerate": analog_rate},
            }))
            .unwrap();
            engine.start(opts).unwrap();
            let t0 = Instant::now();
            while !matches!(engine.status().state, crate::engine::AcqState::Done | crate::engine::AcqState::Error) && t0.elapsed().as_secs() < 15 {
                std::thread::sleep(Duration::from_millis(20));
            }
            engine.stop();
            let (st, snap) = (engine.status(), engine.snapshot());
            let timing = snap.analog.timing();
            eprintln!("{} MS/s {on:?} + {analog:?} at {}: {:?} {} {} samples", rate as f64 / 1e6, analog_rate as f64 / 1e6, st.state, st.message, st.samples);
            let mut ok = st.state == crate::engine::AcqState::Done && st.samples == rate * 3 && st.recorded.clone().unwrap_or_else(|| (0..16).collect()) == on;
            for (k, c) in analog.iter().enumerate() {
                let Some(hz) = wired.iter().find(|w| w.0 == *c).map(|w| w.1 as f64) else { continue };
                let v = snap.analog.samples(k, 0, 200_000_000);
                let (lo, hi) = v.iter().take((analog_rate / 500) as usize).fold((f32::MAX, f32::MIN), |(l, h), &x| (l.min(x), h.max(x)));
                let mid = (lo + hi) / 2.0;
                // Time of each rising edge, in digital samples.
                let mut low = false;
                let mut rises = Vec::new();
                for (i, w) in v.windows(2).enumerate() {
                    low |= w[0] < mid - 1.0;
                    if low && w[0] < mid && w[1] >= mid {
                        rises.push(timing.offset + (i as f64 + ((mid - w[0]) / (w[1] - w[0])) as f64) * timing.step);
                        low = false;
                    }
                }
                let f = (rises.len() - 1) as f64 * rate as f64 / (rises[rises.len() - 1] - rises[0]);
                let mut lag: Vec<f64> = Vec::new();
                if on.contains(c) {
                    for &r in rises.iter().skip(1).take(2000) {
                        let near = std::iter::successors(snap.next_change(1 << c, (r as u64).saturating_sub(rate / 40_000)), |&p| snap.next_change(1 << c, p))
                            .map(|p| r - (p as f64 - 0.5))
                            .take(3)
                            .min_by(|a, b| a.abs().total_cmp(&b.abs()));
                        lag.extend(near.map(|d| d * 1e9 / rate as f64));
                    }
                    lag.sort_by(f64::total_cmp);
                }
                let worst = 1e9 / (rate.min(analog_rate)) as f64;
                ok &= (f / hz - 1.0).abs() < 1e-3 && v.len() as f64 >= analog_rate as f64 * 2.999;
                ok &= lag.is_empty() || lag[lag.len() / 2].abs() < worst;
                eprintln!("  A{c}: {f:.1} Hz, {lo:.2} to {hi:.2} V, analog-digital {:?} ns", (!lag.is_empty()).then(|| [lag[0], lag[lag.len() / 2], lag[lag.len() - 1]].map(f64::round)));
            }
            if !ok {
                failed.push((rate, on, analog_rate));
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }

    /// Loads the bitstream in PRO16_FW over the one that is running.
    #[test]
    #[ignore]
    fn live_reload_fpga() {
        let dirs = hardware_fw();
        let (_iface, mut s) = LogicPro16::new(&format!("{ID_PREFIX}0"), dirs.clone()).unwrap().connect(&|_| {}).unwrap();
        s.load_fpga(&load_firmware(&dirs, BITSTREAM_CACHE).unwrap(), &|_| {}).unwrap();
        s.initialise().unwrap();
        let built = s.read(&[0x6e, 0x6f, 0x70, 0x71]).unwrap();
        eprintln!("FPGA built at {}, status 0x{:02x}", u32::from_le_bytes(built.try_into().unwrap()), s.status().unwrap());
    }

    /// Switching the front end makes real level changes on every input.
    #[test]
    #[ignore]
    fn live_edges_on_every_channel() {
        let drv = LogicPro16::new(&format!("{ID_PREFIX}0"), hardware_fw()).unwrap();
        for (rate, channels) in [(12_500_000u64, 16usize), (125_000_000, 16), (250_000_000, 8), (500_000_000, 4)] {
            let (iface, mut s) = drv.connect(&|_| {}).unwrap();
            let mut data = iface.endpoint::<Bulk, In>(EP_DATA_IN).unwrap();
            s.power(true).unwrap();
            s.write(&capture_registers(&digital(rate, channels), 1.5).unwrap()).unwrap();
            data.clear_halt().wait().unwrap();
            s.expect(&[CMD_ARM], &[7, 0]).unwrap();
            // 40 ms of samples.
            let size = (rate as usize * channels / 8 / 25).div_ceil(32 * 24 * 1024) * 32 * 1024;
            for _ in 0..24 {
                data.submit(Buffer::new(size));
            }
            std::thread::sleep(Duration::from_millis(5));
            s.write(&[(REG_CONTROL, 1)]).unwrap();
            for v in [0, 3, 0, 3] {
                std::thread::sleep(Duration::from_millis(4));
                s.write(&[(REG_POWER, v)]).unwrap();
            }
            let mut unpacker = FrameUnpacker::new(&digital(1_000_000, channels), None);
            let (mut prev, mut edges, mut near) = (0u16, [0u32; 16], [0u32; 16]);
            let mut last = [0u64; 16];
            let mut at = 0u64;
            while data.pending() > 0 {
                let c = data.wait_next_complete(Duration::from_secs(1)).expect("data");
                c.status.unwrap();
                for b in unpacker.push(&c.buffer).chunks_exact(2) {
                    let v = u16::from_le_bytes([b[0], b[1]]);
                    let mut diff = v ^ prev;
                    while diff != 0 {
                        let ch = diff.trailing_zeros() as usize;
                        diff &= diff - 1;
                        edges[ch] += 1;
                        near[ch] += (last[ch] != 0 && at - last[ch] < 32) as u32;
                        last[ch] = at;
                    }
                    prev = v;
                    at += 1;
                }
            }
            s.stop().unwrap();
            eprintln!("{rate:>9} S/s, {at} samples\n  edges {edges:?}\n  within 32 samples of another {near:?}");
            assert!(edges[..channels].iter().all(|&e| e >= 2) && edges[channels..].iter().all(|&e| e == 0));
        }
    }

    #[test]
    #[ignore]
    fn live_stop_and_overflow_recovery() {
        let mut drv = LogicPro16::new(&format!("{ID_PREFIX}0"), hardware_fw()).unwrap();
        let mut run = |stall: Duration, stop_after: Option<Duration>| {
            let (stop, t0, mut n) = (AtomicBool::new(false), Instant::now(), 0usize);
            let res = drv.acquire(
                12_500_000,
                &mut |d| {
                    n += d.len() / 2;
                    std::thread::sleep(stall);
                    if stop_after.is_some_and(|s| t0.elapsed() > s) {
                        stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                    n < 12_500_000
                },
                &stop,
                &|_| {},
            );
            eprintln!("stall {stall:?}: {res:?} after {n} samples, {:?}", t0.elapsed());
            res
        };
        for _ in 0..3 {
            run(Duration::ZERO, Some(Duration::from_millis(400))).unwrap();
            assert!(run(Duration::from_millis(500), None).unwrap_err().contains("lost samples"));
            run(Duration::ZERO, None).unwrap();
        }
    }
}
