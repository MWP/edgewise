//! Native USB driver for the Link Instruments MSO-9212 (`3195:0030`), a USB
//! oscilloscope with 2 analog and 12 logic channels.
//!
//! Unlike the logic analyzers it does not stream: it fills its own memory,
//! waits for its own trigger, and is then read out. See `Driver::block_mode`.
//!
//! The FPGA image (`mso9212.bit`) is Link Instruments' and is never shipped
//! with Edgewise. It is loaded from the firmware folders.
//!
//! The front end switches relays. They only move when the scope is opened or
//! the range changes, so the open scope is kept between captures.

use super::{
    is_missing_winusb_error, missing_winusb_message, usb_needs_winusb_driver, usb_port_key, AnalogSettings, AnalogSpec, AnalogTrigger,
    Block, BlockRequest, BlockState, Coupling, DeviceInfo, Driver, ScopeChannel, ScopeSpec, VoltageThresholdSpec,
};
use crate::engine::DeviceStart;
use crate::trigger::{Condition, TriggerTerm};
use nusb::transfer::{Buffer, Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient, TransferError};
use nusb::{Endpoint, MaybeFuture};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

const VID: u16 = 0x3195;
const PID: u16 = 0x0030;
const NAME: &str = "Link Instruments MSO-9212";
const EP_OUT: u8 = 0x02;
const EP_IN: u8 = 0x81;
const TIMEOUT: Duration = Duration::from_millis(2000);

/// Names the FPGA image may have; the second one is what sigrok looks for.
const FIRMWARE: [&str; 2] = ["mso9212.bit", "link-mso9212-fpga.bitstream"];
const FPGA_IMAGE_LEN: usize = 283_776;
const FPGA_PADDED_LEN: usize = 283_851;

const LOGIC_CHANNELS: usize = 12;
const MODEL_MSO9212: u8 = 3;

// Vendor request values.
const V_BULK: u16 = 0x82;
const V_REGS: u16 = 0x83;
const V_READ: u16 = 0x84;
const V_WRITE: u16 = 0x85;
const V_GPIO_DIR: u16 = 0x89;
const V_GPIO_IN: u16 = 0x8a;
const V_GPIO_OUT: u16 = 0x8b;
const V_SUB: u16 = 0x8c;
const V_LINK: u16 = 0x8e;

const BULK_READ_MAX: usize = 0xf000;
const BULK_WRITE_MAX: usize = 0xffff;

// Registers behind `V_REGS`.
const R_I2C: u8 = 0xc0;
const R_CTRL: u8 = 0xc1;
const R_FPGA: u8 = 0xc2;
const R_MODE: u8 = 0xe0;
const R_RATE: u8 = 0xe1;
const R_TRIG: u8 = 0xe2;
const R_FIFO: u8 = 0xe3;
const R_ADC: u8 = 0xe4;
const R_LEVEL: u8 = 0xe5;
const R_WIDTH0: u8 = 0xe7;
const R_WIDTH1: u8 = 0xe8;
const R_COUNT: u8 = 0xe9;

const CTRL_IDLE: u8 = 0x0b;
const CTRL_CH12: u8 = 0x09;

const TRIG_LOGIC: u8 = 0x02;
const TRIG_EDGE: u8 = 0x10;
const TRIG_FORCE: u8 = 0x20;

const STATUS_WAITING: u8 = 1;
const STATUS_DONE: u8 = 7;

// ADC registers.
const ADC_CONFIG: u8 = 0x1;
const ADC_GAIN_CH2: u8 = 0x3;
const ADC_GAIN_CH1: u8 = 0xb;
const ADC_DES: u8 = 0xd;
const ADC_DES_ADJUST: u8 = 0xe;

// DAC control bytes.
const DAC_OFFSET: [u8; 2] = [0x14, 0x10];
const DAC_THRESHOLD: u8 = 0x12;
const DAC_CAL: u8 = 0x16;

/// Relays need time to settle, their contacts bounce.
const RELAY_SETTLE: Duration = Duration::from_millis(500);

/// Ranges in mV per division, with their expander codes (AC coupled).
const RANGES: [(u32, u8); 9] =
    [(5, 0x27), (10, 0x25), (20, 0x24), (50, 0x2d), (100, 0x2c), (200, 0x28), (500, 0x4d), (1000, 0x4c), (2000, 0x48)];
const RANGE_CAL: u8 = 0x8c;
const RANGE_GND: u8 = 0x80;
const RANGE_DC: u8 = 0x10;
const CODES_PER_DIV: f64 = 25.0;
/// Code for 0 V. Not mid-scale (0x80): the trigger circuit misreads the
/// 0x7f/0x80 step at 250 MS/s, and most signals rest at 0 V.
const ZERO_CODE: u8 = 0x88;

const DEPTHS: [usize; 7] = [4 << 10, 64 << 10, 128 << 10, 256 << 10, 512 << 10, 1 << 20, 2 << 20];
/// The first samples in memory are left over from earlier captures.
const HEAD: usize = 80;
/// Longest capture, in samples.
pub const MAX_SAMPLES: u64 = ((2 << 20) - HEAD) as u64;

struct Rate {
    hz: u64,
    code: u8,
    /// Samples from the trigger event to where the memory says it is.
    trig_analog: i32,
    trig_logic: i32,
    /// Samples by which logic data is stored too early.
    logic_delay: usize,
}

const fn rate(hz: u64, code: u8, trig_analog: i32, trig_logic: i32, logic_delay: usize) -> Rate {
    Rate { hz, code, trig_analog, trig_logic, logic_delay }
}

const RATES: &[Rate] = &[
    rate(1_000, 0x33, 5, 1, 1),
    rate(2_000, 0x32, 5, 1, 1),
    rate(5_000, 0x31, 5, 1, 1),
    rate(10_000, 0x30, 5, 1, 1),
    rate(20_000, 0x2f, 5, 1, 1),
    rate(50_000, 0x2e, 5, 1, 1),
    rate(100_000, 0x0d, 5, 1, 1),
    rate(200_000, 0x0c, 5, 1, 1),
    rate(500_000, 0x0b, 5, 1, 1),
    rate(1_000_000, 0x0a, 5, 1, 1),
    rate(2_000_000, 0x09, 5, 1, 1),
    rate(5_000_000, 0x08, 5, 1, 1),
    rate(10_000_000, 0x07, 5, 1, 1),
    rate(25_000_000, 0x06, 5, 2, 2),
    rate(50_000_000, 0x05, 5, 3, 3),
    rate(125_000_000, 0x04, 5, 5, 5),
    rate(250_000_000, 0x03, 1, 8, 10),
    rate(500_000_000, 0x02, -1, 14, 20),
    rate(1_000_000_000, 0x01, -2, 30, 42),
];
const DEFAULT_SAMPLERATE: u64 = 25_000_000;

/// Logic threshold bytes for -1.9 V to 6.1 V in steps of 0.1 V.
const THRESHOLDS: [u8; 81] = [
    0x03, 0x06, 0x09, 0x0c, 0x0f, 0x12, 0x15, 0x19, 0x1c, 0x1f, 0x22, 0x25, 0x28, 0x2b, 0x2e, 0x32, 0x35, 0x38, 0x3b, 0x3e, 0x41,
    0x44, 0x47, 0x4b, 0x4e, 0x51, 0x54, 0x57, 0x5a, 0x5d, 0x60, 0x64, 0x67, 0x6a, 0x6d, 0x70, 0x73, 0x76, 0x79, 0x7d, 0x80, 0x83,
    0x86, 0x89, 0x8c, 0x8f, 0x92, 0x96, 0x99, 0x9c, 0x9f, 0xa2, 0xa5, 0xa8, 0xab, 0xaf, 0xb2, 0xb5, 0xb8, 0xbb, 0xbe, 0xc1, 0xc4,
    0xc8, 0xcb, 0xce, 0xd1, 0xd4, 0xd7, 0xda, 0xdd, 0xe1, 0xe4, 0xe7, 0xea, 0xed, 0xf0, 0xf3, 0xf6, 0xfa, 0xfd,
];

fn threshold_byte(volts: f64) -> u8 {
    THRESHOLDS[((volts + 1.9) * 10.0).round().clamp(0.0, 80.0) as usize]
}

// ---- Capture layout ----

/// Where the requested samples are in the scope's memory.
#[derive(Debug, PartialEq)]
struct Plan {
    depth_code: u8,
    depth: usize,
    interleaved: bool,
    pre: usize,
    /// Memory words recorded after the trigger.
    post_words: u32,
    first: usize,
    len: usize,
}

fn plan(rate: &Rate, len: usize, pretrigger: f64, logic: bool) -> Result<Plan, String> {
    let depth_code = DEPTHS
        .iter()
        .position(|&d| d >= len + HEAD)
        .ok_or_else(|| format!("The {NAME} records up to {MAX_SAMPLES} samples. Choose a shorter duration or a lower sample rate."))?;
    let depth = DEPTHS[depth_code];
    let interleaved = rate.hz > 500_000_000;
    let word = if interleaved { 8 } else { 4 };
    let pre = (pretrigger.clamp(0.0, 1.0) * len.saturating_sub(1) as f64) as usize;
    let delay = if logic { rate.trig_logic } else { rate.trig_analog };
    // The scope stops a number of words after the trigger, so the samples
    // wanted are at the end of the memory. A count of 1 does not work.
    let post = (len - pre) as i32 + delay;
    let post_words = ((post + word - 1) / word).max(2);
    let first = depth as i32 - post_words * word + delay - pre as i32;
    let first = first.clamp(0, (depth - len) as i32) as usize;
    Ok(Plan { depth_code: depth_code as u8, depth, interleaved, pre, post_words: post_words as u32, first, len })
}

fn range_code(range_mv: u32) -> Result<u8, String> {
    RANGES
        .iter()
        .find(|r| r.0 == range_mv)
        .map(|r| r.1)
        .ok_or_else(|| format!("The {NAME} has no range of {range_mv} mV/div"))
}

fn expander_code(c: &ScopeChannel) -> Result<u8, String> {
    let range = range_code(c.range_mv)?;
    Ok(match c.coupling {
        Coupling::Ac => range,
        Coupling::Dc => range | RANGE_DC,
        Coupling::Gnd => range & 0x0f | RANGE_GND,
    })
}

/// Volts at the probe tip per ADC step.
fn volts_per_code(c: &ScopeChannel) -> f64 {
    c.range_mv as f64 / 1000.0 / CODES_PER_DIV * c.probe
}

fn analog_trigger(t: &AnalogTrigger, channels: &[ScopeChannel; 2], rate: &Rate) -> Result<HwTrigger, String> {
    let ch = channels.get(t.channel as usize).ok_or_else(|| format!("The {NAME} has no channel CH{}.", t.channel + 1))?;
    if t.channel == 1 && rate.hz > 500_000_000 {
        return Err("CH2 is off at 1 GS/s, so it cannot trigger. Choose a lower sample rate or trigger on CH1.".into());
    }
    let step = volts_per_code(ch);
    // A higher voltage gives a lower code.
    let code = ZERO_CODE as f64 - (t.level / step).round();
    if !(1.0..=254.0).contains(&code) {
        let limit = |code: f64| (ZERO_CODE as f64 - code) * step;
        return Err(format!(
            "The trigger level of {} V is outside the range of CH{} ({:.3} to {:.3} V).",
            t.level,
            t.channel + 1,
            limit(254.0),
            limit(1.0)
        ));
    }
    Ok(HwTrigger::Analog { channel: t.channel, rising: t.rising, code: code as u8 })
}

/// Checks a request and works out what to tell the hardware.
fn prepare(req: &BlockRequest) -> Result<(&'static Rate, [ScopeChannel; 2], HwTrigger, Plan), String> {
    let rate = RATES
        .iter()
        .find(|r| r.hz == req.settings.samplerate)
        .ok_or_else(|| format!("The {NAME} has no sample rate of {} Hz", req.settings.samplerate))?;
    if req.settings.pulse_trigger.is_some() {
        return Err(format!("Pulse-width triggers are not available on the {NAME}."));
    }
    let analog = analog_spec().choose(req.settings.analog.as_ref())?;
    if rate.hz > 500_000_000 && analog.channels.contains(&1) {
        return Err(format!("At 1 GS/s the {NAME} records only CH1. Switch CH2 off or choose a lower sample rate."));
    }
    let channels = [analog.scope[0], analog.scope[1]];
    for (i, c) in channels.iter().enumerate() {
        expander_code(c)?;
        if !(c.probe.is_finite() && c.probe > 0.0) {
            return Err(format!("Bad probe factor for CH{}", i + 1));
        }
    }
    let trig = match (&analog.trigger, &req.settings.trigger[..]) {
        (Some(_), [_, ..]) => {
            return Err(format!("The {NAME} can trigger on an analog channel or on logic channels, not on both."));
        }
        (Some(t), []) => analog_trigger(t, &channels, rate)?,
        (None, terms) => hw_trigger(terms)?,
    };
    // "Until stopped" records as much as the memory holds.
    let len = if req.settings.sample_limit == 0 { MAX_SAMPLES } else { req.settings.sample_limit };
    let len = usize::try_from(len).unwrap_or(usize::MAX - HEAD).min(usize::MAX - HEAD);
    let p = plan(rate, len, req.pretrigger, matches!(trig, HwTrigger::Logic { .. }))?;
    Ok((rate, channels, trig, p))
}

/// Trigger as the scope's hardware can do it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum HwTrigger {
    /// None: forced as soon as the pre-trigger part is recorded.
    Free,
    /// Fires when all channels in `care` get to their level in `value`.
    Logic { value: u16, care: u16 },
    Analog { channel: u8, rising: bool, code: u8 },
}

fn hw_trigger(terms: &[TriggerTerm]) -> Result<HwTrigger, String> {
    if terms.is_empty() {
        return Ok(HwTrigger::Free);
    }
    let edges = terms.iter().filter(|t| !matches!(t.condition, Condition::High | Condition::Low)).count();
    // The scope compares levels and fires when they start to match. For one
    // channel that is an edge, for more it cannot tell which one changed.
    if edges > 0 && terms.len() > 1 {
        return Err(format!("The {NAME} can trigger on an edge of one channel, or on High and Low levels of several."));
    }
    let (mut value, mut care) = (0u16, 0u16);
    for t in terms {
        if t.channel as usize >= LOGIC_CHANNELS {
            return Err(format!("The {NAME} has no logic channel D{}.", t.channel));
        }
        let bit = 1u16 << t.channel;
        care |= bit;
        match t.condition {
            Condition::High | Condition::Rising => value |= bit,
            Condition::Low | Condition::Falling => value &= !bit,
            Condition::Edge => return Err(format!("The {NAME} cannot trigger on any edge. Choose rising or falling.")),
        }
    }
    Ok(HwTrigger::Logic { value, care })
}

fn mode_reg(rate: &Rate) -> u8 {
    0x08 | (rate.hz < 500_000_000) as u8
}

fn trig_reg(trig: HwTrigger) -> u8 {
    TRIG_EDGE
        | match trig {
            HwTrigger::Free => 0,
            HwTrigger::Logic { .. } => TRIG_LOGIC,
            HwTrigger::Analog { channel, .. } => channel,
        }
}

/// Register list that starts a capture.
fn arm_list(rate: &Rate, p: &Plan, trig: HwTrigger) -> Vec<u8> {
    let pre = ((p.pre + HEAD) >> 2 | 3) as u32;
    let post = p.post_words.wrapping_neg();
    let base = p.depth_code << 5;
    let b = |v: u32, i: u32| (v >> (8 * i)) as u8;
    let (count, level, pattern, ignore) = match trig {
        HwTrigger::Free => ([0x00, 0xff, 0xff], [ZERO_CODE, 0xff], 0xffff, 0xffff),
        HwTrigger::Logic { value, care } => ([0xff, 0, 0], [0, 0], value, !care & 0x0fff),
        HwTrigger::Analog { rising: true, code, .. } => ([0x00, 0xff, 0xff], [code, 0xff], 0xffff, 0xffff),
        HwTrigger::Analog { rising: false, code, .. } => ([0x00, 0xff, 0xff], [0x00, code], 0xffff, 0xffff),
    };
    [
        [R_CTRL, CTRL_IDLE],
        [R_COUNT, b(pre, 2)],
        [R_COUNT, b(pre, 1)],
        [R_COUNT, b(pre, 0)],
        [R_FIFO, 0x09],
        [R_FIFO, 0x01],
        [R_FIFO, 0x00],
        [R_COUNT, b(post, 2)],
        [R_COUNT, b(post, 1)],
        [R_COUNT, b(post, 0)],
        [R_FIFO, 0x02],
        [R_FIFO, 0x00],
        [R_LEVEL, level[0]],
        [R_LEVEL, level[1]],
        [0xe6, 0],
        [0xe6, 0],
        [0xe6, 0],
        [R_WIDTH0, (pattern >> 8) as u8],
        [R_WIDTH0, pattern as u8],
        [R_COUNT, count[0]],
        [R_COUNT, count[1]],
        [R_COUNT, count[2]],
        [R_WIDTH1, (ignore >> 8) as u8],
        [R_WIDTH1, ignore as u8],
        [R_ADC, base | 0x14],
        [R_ADC, base | 0x04],
        [R_TRIG, trig_reg(trig)],
        [R_MODE, mode_reg(rate) | 0xe0],
        [R_RATE, rate.code],
        [R_CTRL, CTRL_CH12],
        [R_FIFO, 0x04],
    ]
    .concat()
}

/// Sorts the memory image into logic samples (2 bytes each) and volts.
fn unpack(raw: &[u8], rate: &Rate, p: &Plan, step: [f64; 2]) -> (Vec<u8>, Vec<Vec<f32>>) {
    let mut logic = vec![0u8; p.len * 2];
    let mut ch1 = vec![0f32; p.len];
    let mut ch2 = vec![0f32; if p.interleaved { 0 } else { p.len }];
    let slot = |i: usize| i.checked_sub(p.first).filter(|&i| i < p.len);
    let put = |v: &mut [f32], step: f64, i: usize, code: u8| {
        if let Some(i) = slot(i) {
            v[i] = ((ZERO_CODE as f64 - code as f64) * step) as f32;
        }
    };
    let mut put_logic = |i: usize, lo: u8, hi: u8| {
        if let Some(i) = slot(i + rate.logic_delay) {
            logic[2 * i] = lo;
            logic[2 * i + 1] = hi & 0x0f;
        }
    };
    if p.interleaved {
        // Both ADCs sample CH1, only the second half of the image is used.
        for (g, b) in raw[2 * p.depth..].chunks_exact(8).enumerate() {
            let i = 4 * g;
            put(&mut ch1, step[0], i, b[1]);
            put(&mut ch1, step[0], i + 1, b[3]);
            put(&mut ch1, step[0], i + 6, b[0]);
            put(&mut ch1, step[0], i + 7, b[2]);
            put_logic(i, b[4], b[6]);
            put_logic(i + 1, b[4], b[6]);
            put_logic(i + 2, b[5], b[6] >> 4);
            put_logic(i + 3, b[5], b[6] >> 4);
        }
        return (logic, vec![ch1]);
    }
    let odd = if rate.hz == 500_000_000 { 3 } else { 1 };
    for (g, b) in raw.chunks_exact(8).enumerate() {
        let i = 2 * g;
        put(&mut ch1, step[0], i, b[1]);
        put(&mut ch1, step[0], i + odd, b[0]);
        put(&mut ch2, step[1], i, b[3]);
        put(&mut ch2, step[1], i + odd, b[2]);
        put_logic(i, b[4], b[6]);
        put_logic(i + 1, b[5], b[6] >> 4);
    }
    (logic, vec![ch1, ch2])
}

// ---- Serial buses driven through registers ----

/// Bit patterns for the I2C lines: bit 0 is SDA, bit 1 is SCL.
fn i2c_byte(out: &mut Vec<u8>, byte: u8) {
    for bit in (0..8).rev() {
        let d = byte >> bit & 1;
        out.extend([d, d | 2, d]);
    }
    out.extend([0, 2, 0]);
}

/// Range and relay expander: one register list per byte on the bus.
fn expander_lists(ch: usize, reg: u8, value: u8) -> [Vec<u8>; 3] {
    let mut first = vec![3, 2, 0];
    i2c_byte(&mut first, 0x40 | (ch as u8) << 1);
    let mut second = vec![];
    i2c_byte(&mut second, reg);
    let mut third = vec![];
    i2c_byte(&mut third, value);
    third.extend([0, 2, 3]);
    [first, second, third].map(|l| l.into_iter().flat_map(|v| [R_I2C, v]).collect())
}

fn dac_bits(ctrl: u8, value: u16) -> Vec<u8> {
    let mut out = vec![3, 2, 0];
    let byte = |out: &mut Vec<u8>, b: u8| {
        i2c_byte(out, b);
        out.extend([0, 0, 0]);
    };
    byte(&mut out, 0x08);
    out.extend([3, 2, 0]);
    for b in [0x98, ctrl, (value >> 8) as u8, value as u8] {
        byte(&mut out, b);
    }
    out.extend([2, 2, 3]);
    out
}

fn adc_bits(base: u8, reg: u8, value: u16) -> Vec<u8> {
    let word = ((reg as u32) | 0x10) << 16 | value as u32;
    let mut out = vec![base | 4, base | 2, base];
    for bit in (0..32).rev() {
        let d = base | (word >> bit & 1) as u8;
        out.extend([d, d | 2]);
    }
    out.extend([base, base | 4, base | 6, base | 4]);
    out
}

fn fpga_stream(image: &[u8]) -> Vec<u8> {
    let mut v: Vec<u8> = image.iter().map(|b| b.reverse_bits()).collect();
    v.resize(FPGA_PADDED_LEN, 0);
    v
}

// ---- Open scope ----

struct Scope {
    iface: nusb::Interface,
    ep_out: Endpoint<Bulk, Out>,
    ep_in: Endpoint<Bulk, In>,
    /// DAC value for mid-scale, from the EEPROM.
    centre: u16,
    depth_code: u8,
    cal_offset: [i32; 2],
    cal_gain: [u16; 2],
    /// Range (mV/div) and expander code each channel is set to.
    applied: [Option<(u32, u8)>; 2],
}

impl Scope {
    fn control_out(&self, value: u16, index: u16, data: &[u8]) -> Result<(), String> {
        let request = if data.len() == 1 { 0x0c } else { 0x04 };
        let c = ControlOut { control_type: ControlType::Vendor, recipient: Recipient::Device, request, value, index, data };
        self.iface.control_out(c, TIMEOUT).wait().map_err(|e| format!("{NAME}: USB control write failed: {e}"))
    }

    fn control_in(&self, value: u16) -> Result<u8, String> {
        let c = ControlIn {
            control_type: ControlType::Vendor,
            recipient: Recipient::Device,
            request: 0x0c,
            value,
            index: 0,
            length: 1,
        };
        let d = self.iface.control_in(c, TIMEOUT).wait().map_err(|e| format!("{NAME}: USB control read failed: {e}"))?;
        d.first().copied().ok_or_else(|| format!("{NAME}: empty USB control reply"))
    }

    fn select(&self, reg: u8) -> Result<(), String> {
        self.control_out(V_REGS, 0, &[reg])
    }

    /// Writes (register, value) pairs. The last register stays selected.
    fn pairs(&self, list: &[u8]) -> Result<(), String> {
        self.control_out(V_REGS, 0, list)
    }

    fn write_ctrl(&self, value: u8) -> Result<(), String> {
        self.select(R_CTRL)?;
        self.control_out(V_WRITE, 0, &[value])
    }

    fn bulk_header(&self, write: bool, len: usize) -> Result<(), String> {
        let n = (len as u32).to_le_bytes();
        self.control_out(V_BULK, 0, &[write as u8, 0, 0, 0, n[0], n[1], n[2], n[3]])
    }

    fn bulk_write(&mut self, data: &[u8]) -> Result<(), String> {
        for chunk in data.chunks(BULK_WRITE_MAX) {
            self.bulk_header(true, chunk.len())?;
            let c = self.ep_out.transfer_blocking(Buffer::from(chunk.to_vec()), TIMEOUT);
            c.status.map_err(|e| bulk_error("write", e))?;
        }
        Ok(())
    }

    fn bulk_read(&mut self, len: usize) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        out.try_reserve_exact(len).map_err(|_| "Not enough memory to read the capture".to_string())?;
        while out.len() < len {
            let want = (len - out.len()).min(BULK_READ_MAX);
            self.bulk_header(false, want)?;
            let end = out.len() + want;
            while out.len() < end {
                let left = end - out.len();
                let c = self.ep_in.transfer_blocking(Buffer::new(left.next_multiple_of(512)), TIMEOUT);
                c.status.map_err(|e| bulk_error("read", e))?;
                if c.buffer.is_empty() {
                    return Err(format!("{NAME}: the scope sent too little data"));
                }
                out.extend_from_slice(&c.buffer[..c.buffer.len().min(left)]);
            }
        }
        Ok(out)
    }

    fn adc(&mut self, reg: u8, value: u16) -> Result<(), String> {
        let base = self.depth_code << 5;
        self.pairs(&[R_CTRL, 0x0b, R_ADC, base | 4])?;
        self.bulk_write(&adc_bits(base, reg, value))
    }

    fn dac(&mut self, ctrl: u8, value: u16) -> Result<(), String> {
        self.pairs(&[R_I2C, 0x03])?;
        self.bulk_write(&dac_bits(ctrl, value))
    }

    fn expander(&self, ch: usize, reg: u8, value: u8) -> Result<(), String> {
        expander_lists(ch, reg, value).iter().try_for_each(|l| self.pairs(l))
    }

    fn eeprom_word(&self, addr: u8) -> Result<u16, String> {
        let command = 0b110 << 6 | addr as u16;
        for bit in (0..9).rev() {
            let d = ((command >> bit & 1) as u8) << 2;
            self.control_out(V_GPIO_OUT, 0, &[d | 0x11])?;
            self.control_out(V_GPIO_OUT, 0, &[d | 0x13])?;
        }
        self.control_out(V_GPIO_OUT, 0, &[0x11])?;
        self.control_out(V_GPIO_OUT, 0, &[0x11])?;
        let mut word = 0u16;
        for _ in 0..16 {
            self.control_out(V_GPIO_OUT, 0, &[0x13])?;
            word = word << 1 | (self.control_in(V_GPIO_IN)? >> 3 & 1) as u16;
            self.control_out(V_GPIO_OUT, 0, &[0x11])?;
        }
        self.control_out(V_GPIO_OUT, 0, &[0x10])?;
        Ok(word)
    }

    fn load_fpga(&mut self, stream: &[u8]) -> Result<bool, String> {
        self.write_ctrl(0x04)?;
        sleep(Duration::from_millis(1000));
        for v in [0x0f, 0x8f, 0xcf] {
            self.write_ctrl(v)?;
        }
        sleep(Duration::from_millis(5));
        self.write_ctrl(0x8f)?;
        self.select(R_FPGA)?;
        for _ in 0..33 {
            if self.control_in(V_READ)? & 0x80 != 0 {
                break;
            }
        }
        self.write_ctrl(0x80)?;
        self.select(R_FPGA)?;
        self.bulk_write(stream)?;
        sleep(Duration::from_millis(10));
        let done = self.control_in(V_READ)? & 0x40 != 0;
        self.pairs(&[R_CTRL, CTRL_IDLE])?;
        Ok(done)
    }

    fn close(&self) -> Result<(), String> {
        self.write_ctrl(0xcf)?;
        self.control_out(V_GPIO_OUT, 0, &[0x00])
    }

    fn start_up(&mut self, stream: &[u8]) -> Result<bool, String> {
        self.control_in(V_LINK)?;
        self.control_out(V_SUB, 0x10, &[0x04])?;
        self.control_out(V_SUB, 0x0f, &[0x01])?;
        self.select(R_FPGA)?;
        let model = self.control_in(V_READ)? & 0x0f;
        if model != MODEL_MSO9212 {
            return Err(format!("This Link Instruments scope is not an MSO-9212 (model code {model}). Only that model is supported."));
        }
        self.control_out(V_GPIO_DIR, 0, &[0x77])?;
        self.control_out(V_GPIO_OUT, 0, &[0x10])?;
        sleep(Duration::from_millis(200));
        self.centre = match self.eeprom_word(0x3f)? {
            0x3131 => 0x7fc0,
            0x0000 | 0xffff | 0x3031 => 0x7f70,
            _ => 0x8000,
        };
        self.load_fpga(stream)
    }

    /// Mean ADC code times 256 at the calibration input.
    fn cal_sum(&mut self) -> Result<i32, String> {
        sleep(Duration::from_millis(1));
        // The DAC's register is still selected, this is how the scope wants it.
        let d = self.bulk_read(0x114)?;
        Ok(d[16..272].iter().map(|&b| b as i32).sum())
    }

    fn offset_dac(&mut self, ch: usize, zero: u8) -> Result<(), String> {
        let v = (0x80 - zero as i32) * 0x80 + self.cal_offset[ch] + self.centre as i32;
        self.dac(DAC_OFFSET[ch], v.clamp(0, 0xffff) as u16)
    }

    fn calibrate_offset(&mut self, ch: usize) -> Result<(), String> {
        for _ in 0..25 {
            self.offset_dac(ch, 0x80)?;
            let sum = self.cal_sum()?;
            let mean = sum >> 8;
            let step = (sum - 0x8000) / 2;
            match mean {
                0x80 => return Ok(()),
                0x7f | 0x81 => {
                    self.cal_offset[ch] += step / 2;
                    return Ok(());
                }
                _ => self.cal_offset[ch] += step,
            }
        }
        Err(format!("{NAME}: calibrating the offset of CH{} failed", ch + 1))
    }

    fn calibrate_gain(&mut self, ch: usize) -> Result<(), String> {
        let reg = [ADC_GAIN_CH1, ADC_GAIN_CH2][ch];
        for _ in 0..25 {
            self.adc(reg, self.cal_gain[ch] | 0x7f)?;
            self.dac(DAC_CAL, self.centre - 0x7100)?;
            let low = self.cal_sum()? >> 8;
            self.dac(DAC_CAL, self.centre.saturating_add(0x7100))?;
            let high = self.cal_sum()? >> 8;
            let error = (high - low).abs() - 200;
            let step = error * if error.abs() == 1 { 0x80 } else { 0x100 };
            self.cal_gain[ch] = (self.cal_gain[ch] as i32 + step).clamp(0x4000, 0xff80) as u16;
            if error.abs() <= 1 {
                return Ok(());
            }
        }
        Err(format!("{NAME}: calibrating the gain of CH{} failed", ch + 1))
    }

    /// Switches a channel to its settings if they changed. Moves relays.
    fn set_up_channel(&mut self, ch: usize, want: &ScopeChannel) -> Result<(), String> {
        let code = expander_code(want)?;
        match self.applied[ch] {
            Some(a) if a == (want.range_mv, code) => return Ok(()),
            // Only the coupling changed, the calibration still holds.
            Some((range, _)) if range == want.range_mv => {
                self.applied[ch] = None;
                self.expander(ch, 1, code)?;
                sleep(RELAY_SETTLE);
                self.applied[ch] = Some((range, code));
                return Ok(());
            }
            _ => self.applied[ch] = None,
        }
        self.pairs(&[R_CTRL, CTRL_CH12, R_RATE, 0x4f, R_MODE, [0x61, 0xa1][ch]])?;
        // Dual-edge sampling survives a restart and would spoil calibrating CH2.
        self.adc(ADC_DES, 0x7fff)?;
        self.expander(ch, 1, RANGE_CAL)?;
        self.adc([ADC_GAIN_CH1, ADC_GAIN_CH2][ch], self.cal_gain[ch] | 0x7f)?;
        self.dac(DAC_CAL, self.centre)?;
        sleep(RELAY_SETTLE);
        self.calibrate_offset(ch)?;
        self.calibrate_gain(ch)?;
        self.dac(DAC_CAL, self.centre)?;
        let divider = code & 0x0f;
        if divider != RANGE_CAL & 0x0f {
            self.expander(ch, 1, divider | RANGE_GND)?;
            sleep(RELAY_SETTLE);
            self.calibrate_offset(ch)?;
        }
        self.expander(ch, 1, code)?;
        self.offset_dac(ch, ZERO_CODE)?;
        sleep(RELAY_SETTLE);
        self.applied[ch] = Some((want.range_mv, code));
        Ok(())
    }

    fn open(info: &nusb::DeviceInfo, stream: &[u8], progress: &dyn Fn(&str)) -> Result<Scope, String> {
        progress("Opening the scope…");
        let dev = info.open().wait().map_err(open_error)?;
        let iface = dev.claim_interface(0).wait().map_err(open_error)?;
        let ep_out = iface.endpoint::<Bulk, Out>(EP_OUT).map_err(open_error)?;
        let ep_in = iface.endpoint::<Bulk, In>(EP_IN).map_err(open_error)?;
        let mut s =
            Scope { iface, ep_out, ep_in, centre: 0x8000, depth_code: 0, cal_offset: [0; 2], cal_gain: [0xc000; 2], applied: [None; 2] };
        progress("Loading the scope's FPGA…");
        if !s.start_up(stream)? {
            // Seen after a program was killed without closing the scope.
            s.close()?;
            sleep(Duration::from_millis(1000));
            if !s.start_up(stream)? {
                return Err(format!("{NAME}: the FPGA did not start. Unplug the scope, plug it in again and retry."));
            }
        }
        s.adc(ADC_CONFIG, 0xb4ff)?;
        s.adc(ADC_DES_ADJUST, 0x87ff)?;
        s.pairs(&[R_ADC, 0x0c, R_ADC, 0x04])?;
        for ch in 0..2 {
            s.expander(ch, 3, 0)?;
            s.expander(ch, 1, 0)?;
        }
        Ok(s)
    }

    fn status(&self, mode: u8) -> Result<u8, String> {
        self.pairs(&[R_MODE, mode | 0xe0])?;
        Ok(self.control_in(V_READ)? & 7)
    }

    /// Stops a capture. No forced trigger: the scope would remember it and
    /// the next capture would trigger at once. The last two values clear one.
    fn abort(&self, mode: u8) -> Result<(), String> {
        self.pairs(&[
            R_CTRL, CTRL_IDLE, R_MODE, mode & 0xfc, R_CTRL, CTRL_CH12, R_MODE, 0xd3, R_MODE, 0x13,
        ])
    }

    /// `None` when stopped.
    fn capture(
        &mut self,
        rate: &Rate,
        p: &Plan,
        trig: HwTrigger,
        threshold: f64,
        stop: &AtomicBool,
        on: &dyn Fn(BlockState),
    ) -> Result<Option<Vec<u8>>, String> {
        self.dac(DAC_THRESHOLD, (0xff - threshold_byte(threshold) as u16) << 8)?;
        self.depth_code = p.depth_code;
        let gain1 = self.cal_gain[0] | 0x7f;
        let gain2 = if p.interleaved { gain1 } else { self.cal_gain[1] | 0x7f };
        self.adc(ADC_DES, if p.interleaved { 0xffff } else { 0x7fff })?;
        self.adc(ADC_GAIN_CH1, gain1)?;
        self.adc(ADC_GAIN_CH2, gain2)?;
        self.pairs(&arm_list(rate, p, trig))?;
        on(BlockState::Started);
        // The pre-trigger part is recorded before the scope starts waiting.
        let (mut armed, mut fired) = (false, trig == HwTrigger::Free);
        let mode = mode_reg(rate);
        // Time to record the whole memory, for noticing a scope that hangs.
        let fill = Duration::from_secs_f64(p.depth as f64 / rate.hz as f64);
        let mut deadline = Instant::now() + fill + Duration::from_secs(3);
        loop {
            if stop.load(Ordering::Relaxed) {
                self.abort(mode)?;
                return Ok(None);
            }
            let state = self.status(mode)?;
            if !fired {
                if state == STATUS_WAITING && !armed {
                    armed = true;
                    on(BlockState::Armed);
                } else if state == STATUS_DONE || (armed && state != STATUS_WAITING) {
                    fired = true;
                    on(BlockState::Triggered);
                }
            }
            match state {
                STATUS_DONE => break,
                STATUS_WAITING if trig == HwTrigger::Free => {
                    let t = trig_reg(trig);
                    self.pairs(&[R_TRIG, t | TRIG_FORCE, R_TRIG, t])?;
                }
                // Waiting for a trigger may take for ever.
                STATUS_WAITING => deadline = Instant::now() + fill + Duration::from_secs(3),
                _ => {}
            }
            if Instant::now() > deadline {
                let _ = self.abort(mode);
                return Err(format!("{NAME}: the capture did not finish"));
            }
            sleep(Duration::from_millis(2));
        }
        self.pairs(&[R_CTRL, CTRL_CH12, R_MODE, 0xd3, R_MODE, 0x13, R_FIFO, 0x08])?;
        self.bulk_read(4 * p.depth).map(Some)
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn bulk_error(what: &str, e: TransferError) -> String {
    match e {
        TransferError::Cancelled => format!("{NAME}: USB bulk {what} timed out"),
        e => format!("{NAME}: USB bulk {what} failed: {e}"),
    }
}

fn open_error(e: nusb::Error) -> String {
    if is_missing_winusb_error(&e) {
        return missing_winusb_message(NAME);
    }
    match e.kind() {
        nusb::ErrorKind::Busy => format!("The {NAME} is in use by another app. Close it and try again."),
        _ => format!("Opening the {NAME}: {e}"),
    }
}

// ---- Driver ----

/// The open scope, kept between captures. `None` while a capture uses it.
static OPEN: Mutex<Option<(String, Scope)>> = Mutex::new(None);

/// Closes the scope if it is open, so that other programs can use it.
pub fn release() {
    drop(OPEN.lock().take());
}

fn find_firmware(fw_dirs: &[PathBuf]) -> Option<PathBuf> {
    fw_dirs.iter().flat_map(|d| FIRMWARE.iter().map(move |f| d.join(f))).find(|p| p.is_file())
}

fn load_firmware(fw_dirs: &[PathBuf]) -> Result<Vec<u8>, String> {
    let path = find_firmware(fw_dirs).ok_or_else(|| {
        format!(
            "{} is missing. It comes with Link Instruments' own software. Copy it to the firmware folder \
             (File → Open Firmware Folder) and try again.",
            FIRMWARE[0]
        )
    })?;
    let image = std::fs::read(&path).map_err(|e| format!("Reading {}: {e}", path.display()))?;
    if image.len() != FPGA_IMAGE_LEN {
        return Err(format!("{} is not the MSO-9212's FPGA image: it has {} bytes, not {FPGA_IMAGE_LEN}.", path.display(), image.len()));
    }
    Ok(image)
}

fn id_of(d: &nusb::DeviceInfo) -> String {
    format!("mso9200:{:x}", usb_port_key(d))
}

fn find(id: Option<&str>) -> Vec<nusb::DeviceInfo> {
    let Ok(list) = nusb::list_devices().wait() else { return vec![] };
    list.filter(|d| d.vendor_id() == VID && d.product_id() == PID && id.is_none_or(|id| id == id_of(d))).collect()
}

pub fn scan(fw_dirs: &[PathBuf]) -> Vec<DeviceInfo> {
    find(None)
        .iter()
        .map(|d| {
            let needs_winusb = usb_needs_winusb_driver(d);
            let missing = find_firmware(fw_dirs).is_none();
            DeviceInfo {
                id: id_of(d),
                name: NAME.into(),
                driver: "mso9200".into(),
                channels: LOGIC_CHANNELS,
                samplerates: RATES.iter().map(|r| r.hz).collect(),
                default_samplerate: DEFAULT_SAMPLERATE,
                note: Some(if needs_winusb {
                    "Needs Windows WinUSB driver".into()
                } else if missing {
                    format!("{} is missing from the firmware folder", FIRMWARE[0])
                } else {
                    "CH1, CH2 · D0–D11 · 1 GS/s with CH1 only".into()
                }),
                missing_firmware: missing.then(|| FIRMWARE[0].to_string()),
                needs_winusb_driver: needs_winusb,
                voltage_threshold: Some(VoltageThresholdSpec { min: 0.0, max: 6.0, step: 0.1, default: 1.5, choices: None }),
                max_samples: Some(MAX_SAMPLES),
                port_name: None,
                baud_rate: None,
                vid: None,
                pid: None,
                serial_number: None,
                paired: None,
                analog: Some(analog_spec()),
                digital_limits: Some(vec![LOGIC_CHANNELS as u8; RATES.len()]),
            }
        })
        .collect()
}

fn analog_spec() -> AnalogSpec {
    // At 1 GS/s both converters sample CH1.
    let logic = |inputs, hz| if inputs == 2 && hz > 500_000_000 { 0 } else { LOGIC_CHANNELS as u8 };
    AnalogSpec {
        channels: vec!["CH1".into(), "CH2".into()],
        samplerates: vec![0],
        default_samplerate: 0,
        default_channels: vec![0, 1],
        digital: vec![(1..=2).map(|n| RATES.iter().map(|r| logic(n, r.hz)).collect()).collect()],
        alone: vec![2],
        scope: Some(ScopeSpec { ranges_mv: RANGES.iter().map(|r| r.0).collect(), default_range_mv: 1000 }),
    }
}

const ALL_LOGIC: u16 = (1 << LOGIC_CHANNELS) - 1;

pub struct Mso9200 {
    id: String,
    fw_dirs: Vec<PathBuf>,
    threshold: f64,
    analog: AnalogSettings,
    /// Logic inputs to keep, as a mask; the scope always records them all.
    digital: u16,
}

impl Mso9200 {
    pub fn new(id: &str, fw_dirs: Vec<PathBuf>) -> Result<Mso9200, String> {
        Ok(Mso9200 { id: id.into(), fw_dirs, threshold: 1.5, analog: Default::default(), digital: ALL_LOGIC })
    }
}

impl Driver for Mso9200 {
    fn channels(&self) -> usize {
        LOGIC_CHANNELS
    }

    fn set_voltage_threshold(&mut self, volts: f64) {
        self.threshold = volts;
    }

    fn block_mode(&self) -> bool {
        true
    }

    fn prepare(&mut self, settings: &DeviceStart) -> Result<(), String> {
        super::on_shutdown(release);
        self.analog = analog_spec().choose(settings.analog.as_ref())?;
        self.digital = match &settings.digital {
            Some(on) if on.is_empty() && self.analog.channels.is_empty() => return Err("No channels are switched on".into()),
            Some(on) => on.iter().try_fold(0, |mask, &c| {
                if (c as usize) < LOGIC_CHANNELS { Ok(mask | 1 << c) } else { Err(format!("There is no digital channel D{c}")) }
            })?,
            None => ALL_LOGIC,
        };
        Ok(())
    }

    fn analog_channels(&self) -> Vec<String> {
        self.analog.channels.iter().map(|c| format!("CH{}", c + 1)).collect()
    }

    fn recorded(&self) -> Option<u64> {
        (self.digital != ALL_LOGIC).then_some(self.digital as u64)
    }

    fn check_block(&self, req: &BlockRequest) -> Result<(), String> {
        prepare(req).map(|_| ())
    }

    fn make_ready(&mut self, req: &BlockRequest, stop: &AtomicBool, progress: &dyn Fn(&str)) -> Result<(), String> {
        let (_, channels, _, p) = prepare(req)?;
        let kept = OPEN.lock().take().filter(|(id, _)| *id == self.id);
        let mut scope = match kept {
            Some((_, s)) => s,
            None => {
                let stream = fpga_stream(&load_firmware(&self.fw_dirs)?);
                let info = find(Some(&self.id)).into_iter().next().ok_or_else(|| format!("{NAME} not connected"))?;
                Scope::open(&info, &stream, progress)?
            }
        };
        // At 1 GS/s CH2 is off, so its relays can stay where they are.
        for (ch, want) in channels.iter().enumerate().take(if p.interleaved { 1 } else { 2 }) {
            if scope.applied[ch] != Some((want.range_mv, expander_code(want)?)) {
                progress(&format!("Setting up CH{}…", ch + 1));
                scope.set_up_channel(ch, want)?;
            }
            if stop.load(Ordering::Relaxed) {
                *OPEN.lock() = Some((self.id.clone(), scope));
                return Ok(());
            }
        }
        *OPEN.lock() = Some((self.id.clone(), scope));
        Ok(())
    }

    fn capture_block(
        &mut self,
        req: &BlockRequest,
        stop: &AtomicBool,
        on: &dyn Fn(BlockState),
        progress: &dyn Fn(&str),
    ) -> Result<Option<Block>, String> {
        let (rate, channels, trig, p) = prepare(req)?;
        self.make_ready(req, stop, progress)?;
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let mut scope = OPEN.lock().take().ok_or("The scope was closed")?.1;
        progress("");
        // After an error the scope is closed, and opened afresh next time.
        let raw = scope.capture(rate, &p, trig, self.threshold, stop, on)?;
        *OPEN.lock() = Some((self.id.clone(), scope));
        Ok(raw.map(|raw| {
            let (mut digital, all) = unpack(&raw, rate, &p, channels.map(|c| volts_per_code(&c)));
            let keep = self.digital.to_le_bytes();
            digital.chunks_exact_mut(2).for_each(|s| s.iter_mut().zip(keep).for_each(|(b, k)| *b &= k));
            let analog = self.analog.channels.iter().map(|&c| all[c as usize].clone()).collect();
            Block { digital, analog, trigger: (trig != HwTrigger::Free).then_some(p.pre as u64) }
        }))
    }

    fn acquire(
        &mut self,
        _samplerate: u64,
        _sink: &mut dyn FnMut(&[u8]) -> bool,
        _stop: &AtomicBool,
        _progress: &dyn Fn(&str),
    ) -> Result<(), String> {
        Err(format!("The {NAME} cannot stream"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate_of(hz: u64) -> &'static Rate {
        RATES.iter().find(|r| r.hz == hz).unwrap()
    }

    fn term(channel: u8, condition: Condition) -> TriggerTerm {
        TriggerTerm { channel, condition }
    }

    #[test]
    fn serial_bus_lengths_match_the_captured_traffic() {
        assert_eq!(expander_lists(0, 1, 0x4c).map(|l| l.len()), [60, 54, 60]);
        assert_eq!(dac_bits(DAC_CAL, 0x8000).len(), 159);
        assert_eq!(adc_bits(0, ADC_DES, 0x7fff).len(), 71);
        assert_eq!(fpga_stream(&[0x01, 0xaa])[..2], [0x80, 0x55]);
    }

    #[test]
    fn arm_list_matches_the_captured_one() {
        // 25 MS/s, 256K, D4 = 1. Pre and post counts are those of the capture.
        let p = Plan { depth_code: 3, depth: 256 << 10, interleaved: false, pre: 0, post_words: 1, first: 0, len: 1 };
        let trig = hw_trigger(&[term(4, Condition::High)]).unwrap();
        let mut got = arm_list(rate_of(25_000_000), &p, trig);
        got[3..8].copy_from_slice(&[0x00, R_COUNT, 0x02, R_COUNT, 0x03]);
        got[15..20].copy_from_slice(&[0xff, R_COUNT, 0x02, R_COUNT, 0x05]);
        let want = [
            0xc1, 0x0b, 0xe9, 0x00, 0xe9, 0x02, 0xe9, 0x03, 0xe3, 0x09, 0xe3, 0x01, 0xe3, 0x00, 0xe9, 0xff, 0xe9, 0x02, 0xe9, 0x05,
            0xe3, 0x02, 0xe3, 0x00, 0xe5, 0x00, 0xe5, 0x00, 0xe6, 0x00, 0xe6, 0x00, 0xe6, 0x00, 0xe7, 0x00, 0xe7, 0x10, 0xe9, 0xff,
            0xe9, 0x00, 0xe9, 0x00, 0xe8, 0x0f, 0xe8, 0xef, 0xe4, 0x74, 0xe4, 0x64, 0xe2, 0x12, 0xe0, 0xe9, 0xe1, 0x06, 0xc1, 0x09,
            0xe3, 0x04,
        ];
        assert_eq!(got, want);
    }

    #[test]
    fn plan_puts_the_trigger_where_the_memory_has_it() {
        for r in RATES {
            for (len, pre) in [(1000, 0.0), (4000, 0.1), (100_000, 0.5), (MAX_SAMPLES as usize, 0.1), (3000, 0.9)] {
                for logic in [false, true] {
                    let p = plan(r, len, pre, logic).unwrap();
                    let word = if p.interleaved { 8 } else { 4 };
                    let delay = if logic { r.trig_logic } else { r.trig_analog };
                    let event = p.depth as i32 - p.post_words as i32 * word + delay;
                    assert_eq!(event, (p.first + p.pre) as i32, "{} Hz, {len} samples", r.hz);
                    assert!(p.first + p.len <= p.depth);
                }
            }
        }
        assert!(plan(rate_of(1_000_000), MAX_SAMPLES as usize + 1, 0.1, false).unwrap_err().contains("up to 2097072 samples"));
    }

    #[test]
    fn keeps_the_chosen_logic_inputs() {
        let mut d = Mso9200::new("mso9200:x", vec![]).unwrap();
        let mut choose = |digital: serde_json::Value, analog: serde_json::Value| {
            let s = serde_json::from_value(serde_json::json!({"deviceId": "mso9200:x", "name": "", "samplerate": 25_000_000, "sampleLimit": 0, "trigger": [], "digital": digital, "analog": {"channels": analog, "samplerate": 0}}));
            d.prepare(&s.unwrap()).map(|_| d.recorded())
        };
        use serde_json::json;
        assert_eq!(choose(json!(null), json!([0])), Ok(None));
        assert_eq!(choose(json!([0, 11]), json!([0])), Ok(Some(0x801)));
        assert_eq!(choose(json!([]), json!([0, 1])), Ok(Some(0)));
        assert!(choose(json!([]), json!([])).is_err());
        assert!(choose(json!([12]), json!([0])).unwrap_err().contains("D12"));
    }

    #[test]
    fn unpack_sorts_samples_by_time() {
        for hz in [1_000_000, 500_000_000, 1_000_000_000] {
            let r = rate_of(hz);
            let p = plan(r, 1000, 0.1, true).unwrap();
            // Memory image of a ramp, with the logic data equal to its index.
            let mut raw = vec![0u8; 4 * p.depth];
            let code = |i: usize| i as u8;
            let bits = |i: usize| ((i + r.logic_delay) / 2 * 2) as u16 & 0x0fff;
            if p.interleaved {
                for (g, b) in raw[2 * p.depth..].chunks_exact_mut(8).enumerate() {
                    let i = 4 * g;
                    (b[1], b[3], b[0], b[2]) = (code(i), code(i + 1), code(i + 6), code(i + 7));
                    (b[4], b[5]) = (bits(i) as u8, bits(i + 2) as u8);
                    b[6] = (bits(i) >> 8) as u8 | ((bits(i + 2) >> 8) as u8) << 4;
                }
            } else {
                let odd = if hz == 500_000_000 { 3 } else { 1 };
                for (g, b) in raw.chunks_exact_mut(8).enumerate() {
                    let i = 2 * g;
                    (b[1], b[0], b[3], b[2]) = (code(i), code(i + odd), code(i), code(i + odd));
                    (b[4], b[5]) = (bits(i) as u8, bits(i + 1) as u8);
                    b[6] = (bits(i) >> 8) as u8 | ((bits(i + 1) >> 8) as u8) << 4;
                }
            }
            let (logic, analog) = unpack(&raw, r, &p, [0.04, 0.4]);
            assert_eq!(analog.len(), if p.interleaved { 1 } else { 2 });
            for k in 0..p.len {
                let i = p.first + k;
                let got = u16::from_le_bytes([logic[2 * k], logic[2 * k + 1]]);
                assert_eq!(got, (i / 2 * 2) as u16 & 0x0fff, "{hz} Hz logic {k}");
                for (ch, step) in analog.iter().zip([0.04, 0.4]) {
                    let want = ((ZERO_CODE as f64 - code(i) as f64) * step) as f32;
                    assert_eq!(ch[k], want, "{hz} Hz analog {k}");
                }
            }
        }
    }

    #[test]
    fn triggers_the_hardware_cannot_do_are_refused() {
        assert_eq!(hw_trigger(&[]).unwrap(), HwTrigger::Free);
        let one = |c| hw_trigger(&[term(10, c)]);
        assert_eq!(one(Condition::Rising).unwrap(), HwTrigger::Logic { value: 0x400, care: 0x400 });
        assert_eq!(one(Condition::Falling).unwrap(), HwTrigger::Logic { value: 0, care: 0x400 });
        assert!(one(Condition::Edge).is_err());
        let levels = [term(0, Condition::High), term(1, Condition::Low)];
        assert_eq!(hw_trigger(&levels).unwrap(), HwTrigger::Logic { value: 1, care: 3 });
        assert!(hw_trigger(&[term(0, Condition::Rising), term(1, Condition::High)]).is_err());
        assert!(hw_trigger(&[term(12, Condition::High)]).is_err());
    }

    #[test]
    fn analog_triggers_follow_range_and_probe() {
        let dc = |range_mv, probe| ScopeChannel { range_mv, coupling: Coupling::Dc, probe };
        let slow = rate_of(25_000_000);
        let t = |channel, rising, level| AnalogTrigger { channel, rising, level };
        let chans = [dc(1000, 1.0), dc(100, 10.0)];
        let want = |channel, rising, code| Ok(HwTrigger::Analog { channel, rising, code });
        assert_eq!(analog_trigger(&t(0, true, 0.0), &chans, slow), want(0, true, ZERO_CODE));
        assert_eq!(analog_trigger(&t(0, false, 1.6), &chans, slow), want(0, false, ZERO_CODE - 40));
        assert_eq!(analog_trigger(&t(1, true, 1.6), &chans, slow), want(1, true, ZERO_CODE - 40));
        assert!(analog_trigger(&t(0, true, 6.0), &chans, slow).unwrap_err().contains("-4.720 to 5.400 V"));
        assert!(analog_trigger(&t(1, true, 0.0), &chans, rate_of(1_000_000_000)).is_err());
        assert!(analog_trigger(&t(2, true, 0.0), &chans, slow).is_err());

        let p = plan(slow, 1000, 0.1, false).unwrap();
        let list = arm_list(slow, &p, HwTrigger::Analog { channel: 1, rising: false, code: 0x60 });
        let value = |reg: u8| list.chunks(2).filter(|c| c[0] == reg).map(|c| c[1]).collect::<Vec<_>>();
        assert_eq!((value(R_LEVEL), value(R_TRIG)), (vec![0x00, 0x60], vec![0x11]));
    }

    #[test]
    fn expander_codes_for_range_and_coupling() {
        let code = |range_mv, coupling| expander_code(&ScopeChannel { range_mv, coupling, probe: 1.0 });
        assert_eq!(code(1000, Coupling::Dc), Ok(0x5c));
        assert_eq!(code(200, Coupling::Ac), Ok(0x28));
        assert_eq!(code(200, Coupling::Gnd), Ok(0x88));
        assert!(code(300, Coupling::Dc).is_err());
    }

    #[test]
    fn threshold_table_covers_its_range() {
        assert_eq!((threshold_byte(-1.9), threshold_byte(1.5), threshold_byte(6.1)), (0x03, 0x6d, 0xfd));
        assert_eq!(threshold_byte(99.0), 0xfd);
    }

    fn run(v: serde_json::Value, seconds: f64) -> crate::engine::Engine {
        let e = crate::engine::Engine::new();
        e.set_firmware_dirs(vec![PathBuf::from(std::env::var("MSO9212_FW").expect("set MSO9212_FW"))]);
        e.start(serde_json::from_value(v).unwrap()).unwrap();
        let t0 = Instant::now();
        while !matches!(e.status().state, crate::engine::AcqState::Done | crate::engine::AcqState::Error) && t0.elapsed().as_secs_f64() < seconds {
            sleep(Duration::from_millis(5));
        }
        e
    }

    #[test]
    #[ignore]
    fn live_scope() {
        use crate::engine::AcqState;
        use serde_json::json;
        let fw = vec![PathBuf::from(std::env::var("MSO9212_FW").expect("set MSO9212_FW"))];
        let id = scan(&fw)[0].id.clone();
        let input = |c: &str| json!({"rangeMv": 1000, "coupling": c, "probe": 1.0});
        let opts = |rate: u64, n: u64, ch: serde_json::Value, trigger: serde_json::Value, repeat: bool| {
            let mut a = json!({"channels": ch, "samplerate": 0, "scope": [input("gnd"), input("gnd")]});
            if !trigger.is_null() { a["trigger"] = trigger; }
            json!({"deviceId": id, "samplerate": rate, "sampleLimit": n, "pretrigger": 0.1, "pretriggerTime": 1.0, "analog": a, "repeat": repeat})
        };
        for (rate, n, ch, k) in [(25_000_000u64, 100_000u64, json!([0, 1]), 2usize), (1_000_000_000, 200_000, json!([0]), 1), (25_000_000, 0, json!([0, 1]), 2)] {
            let t0 = Instant::now();
            let e = run(opts(rate, n, ch, json!(null), false), 20.0);
            let (st, snap) = (e.status(), e.snapshot());
            let v = snap.analog.samples(0, 0, snap.len.min(100_000));
            let mean = v.iter().sum::<f32>() / v.len() as f32;
            eprintln!("{rate} S/s: {:?} {:?}, {} samples in {:?}, {} analog, CH1 grounded mean {mean:.3} V", st.state, st.message, snap.len, t0.elapsed(), snap.analog.channel_count());
            assert_eq!((st.state, snap.analog.channel_count()), (AcqState::Done, k));
            assert_eq!(snap.len, if n == 0 { MAX_SAMPLES } else { n });
            assert!(mean.abs() < 0.15);
        }
        // A level that is never reached.
        let e = run(opts(25_000_000, 100_000, json!([0, 1]), json!({"channel": 0, "rising": true, "level": 3.0}), false), 1.5);
        let before = e.status().state;
        e.stop();
        eprintln!("unreached level: {before:?}, then {:?}", e.status().state);
        assert_eq!(before, AcqState::Waiting);
        let e = run(opts(25_000_000, 100_000, json!([0, 1]), json!(null), true), 3.0);
        let frames = e.status().frames;
        e.stop();
        eprintln!("repeat: {frames} captures in 3 s, {:?} {:?}", e.status().state, e.status().message);
        assert!(frames > 5 && e.status().state == AcqState::Done);
        let bad = crate::engine::Engine::new().start(serde_json::from_value(opts(25_000_000, 100_000, json!([0, 1]), json!({"channel": 0, "rising": true, "level": 30.0}), false)).unwrap());
        eprintln!("refused: {bad:?}");
        assert!(bad.unwrap_err().contains("outside the range"));
        e.shutdown();
        assert!(OPEN.lock().is_none(), "released");
    }

    #[test]
    #[ignore]
    fn live_together() {
        use serde_json::json;
        let fw = vec![PathBuf::from(std::env::var("MSO9212_FW").expect("set MSO9212_FW"))];
        let id = scan(&fw)[0].id.clone();
        for scope_triggers in [false, true] {
            let mut scope = json!({"deviceId": id, "name": "Scope", "samplerate": 25_000_000, "sampleLimit": 1_000_000, "analog": {"channels": [0, 1], "samplerate": 0}});
            let mut pro = json!({"deviceId": "saleae:21a9:1006:0", "name": "Pro16", "samplerate": 50_000_000, "sampleLimit": 10_000_000, "digital": [0, 4], "analog": {"channels": [4], "samplerate": 6_250_000}});
            // Without its own trigger the scope starts with the other device.
            if !scope_triggers { pro["trigger"] = json!([{"channel": 0, "condition": "low"}]); } else { scope["analog"]["trigger"] = json!({"channel": 0, "rising": true, "level": 0.0}); scope["analog"]["scope"] = json!([{"rangeMv": 50, "coupling": "dc", "probe": 1.0}, {"rangeMv": 50, "coupling": "dc", "probe": 1.0}]); }
            let e = run(json!({"devices": [scope, pro], "deviceId": "", "samplerate": 50_000_000, "sampleLimit": 0, "pretrigger": 0.1, "pretriggerTime": 0.02}), 12.0);
            let st = e.status();
            eprintln!("own trigger on the Pro 16: {}, {:?} {:?}", !scope_triggers, st.state, st.message);
            for d in &st.devices { eprintln!("  {}: {:?} {} samples at {}, offset {:.0}, {}", d.name, d.state, d.samples, d.samplerate, d.offset, d.message); }
            eprintln!("  trigger {:?}, notice {:?}", st.trigger, st.notice);
            assert_eq!(st.state, crate::engine::AcqState::Done);
            assert!(st.devices.iter().all(|d| d.samples > 0));
            e.shutdown();
        }
    }
}
