//! Synthetic device streaming UART, I2C, SPI and PWM in real time.

use super::{AnalogSettings, AnalogSpec, DeviceInfo, Driver};
use crate::engine::DeviceStart;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, Instant};

pub const ID: &str = "demo";
pub(super) const LOOP_SECS: f64 = 0.02;

const RATES: [u64; 8] = [4_000_000, 8_000_000, 10_000_000, 20_000_000, 25_000_000, 50_000_000, 100_000_000, 200_000_000];

/// The most digital channels at each rate. At 200 MS/s only a few fit, as on real devices whose
/// USB link is full, and each analog channel takes room from them.
fn limits(rates: &[u64], analog: usize) -> Vec<u8> {
    rates.iter().map(|&r| if r >= 200_000_000 { 4 - analog as u8 } else { 8 }).collect()
}

pub fn info() -> DeviceInfo {
    DeviceInfo {
        id: ID.into(),
        name: "Demo device".into(),
        driver: "demo".into(),
        channels: 8,
        samplerates: RATES.to_vec(),
        default_samplerate: 20_000_000,
        note: Some("UART D0 · I²C D1/D2 · SPI D3–D6 · PWM D7".into()),
        missing_firmware: None,
        needs_winusb_driver: false,
        voltage_threshold: None,
        max_samples: None,
        port_name: None,
        baud_rate: None,
        vid: None,
        pid: None,
        serial_number: None,
        paired: None,
        analog: Some(analog_spec(&RATES)),
        digital_limits: Some(limits(&RATES, 0)),
    }
}

/// Analog rates below, above and not in step with the digital ones.
fn analog_spec(rates: &[u64]) -> AnalogSpec {
    let samplerates = vec![0, 100_000, 1_000_000, 12_500_000, 50_000_000];
    AnalogSpec {
        channels: vec!["A0 (RC)".into(), "A1 (Sine)".into()],
        default_samplerate: 0,
        default_channels: vec![0, 1],
        digital: samplerates.iter().map(|_| (1..=2).map(|n| limits(rates, n)).collect()).collect(),
        alone: vec![2; samplerates.len()],
        scope: None,
        samplerates,
    }
}

/// Sends the chosen analog signals along with the digital samples.
struct AnalogFeed {
    tables: Vec<Vec<f32>>,
    /// Analog samples per digital one.
    ratio: f64,
    /// Table entry of sample 0, and entries per analog sample.
    late: f64,
    step: f64,
    sent: u64,
}

impl AnalogFeed {
    fn new(chosen: &AnalogSettings, samplerate: u64, table_rate: Option<u64>, late: f64, ppm: f64) -> AnalogFeed {
        let rate = if chosen.samplerate == 0 { samplerate } else { chosen.samplerate };
        let table_rate = table_rate.unwrap_or(rate);
        let mut all = analog_pattern(table_rate);
        AnalogFeed {
            tables: chosen.channels.iter().map(|&c| std::mem::take(&mut all[c as usize])).collect(),
            ratio: rate as f64 / samplerate as f64,
            late: late * table_rate as f64,
            step: table_rate as f64 / rate as f64 * (1.0 + ppm / 1e6),
            sent: 0,
        }
    }

    /// Sends the samples up to the digital sample `end`.
    fn send(&mut self, end: u64, sink: &mut dyn FnMut(usize, &[f32])) {
        let end = (end as f64 * self.ratio).ceil() as u64;
        for (ch, table) in self.tables.iter().enumerate() {
            let at = |n: u64| (self.late + n as f64 * self.step) as u64 as usize % table.len();
            sink(ch, &(self.sent..end).map(|n| table[at(n)]).collect::<Vec<_>>());
        }
        self.sent = end;
    }
}

fn analog_names(chosen: &AnalogSettings) -> Vec<String> {
    let names = analog_spec(&[]).channels;
    chosen.channels.iter().map(|&c| names[c as usize].clone()).collect()
}

fn own_rate(chosen: &AnalogSettings) -> Option<u64> {
    (chosen.samplerate != 0).then_some(chosen.samplerate)
}

/// The settings of a start, checked against what `info` says the device can do.
fn choose(info: DeviceInfo, settings: &DeviceStart) -> Result<(AnalogSettings, u64), String> {
    let analog = info.analog.as_ref().ok_or("No analog inputs")?.choose(settings.analog.as_ref())?;
    let digital = info.choose_digital(settings.samplerate, &analog, settings.digital.as_deref())?;
    Ok((analog, digital))
}

const ALL: u64 = 0xff;

pub struct Demo {
    analog: AnalogSettings,
    /// Digital channels to record, as a mask.
    digital: u64,
}

impl Default for Demo {
    fn default() -> Self {
        Demo { analog: default_analog(), digital: ALL }
    }
}

fn default_analog() -> AnalogSettings {
    let spec = analog_spec(&[]);
    AnalogSettings { channels: spec.default_channels, samplerate: spec.default_samplerate, trigger: None, scope: vec![] }
}

/// A second device watching the same signals with its own clock, for captures from several devices.
pub const SECOND_ID: &str = "demo-2";
/// How far into the signals the second device starts.
pub const SECOND_LATE_S: f64 = 0.0037;
/// How much slower the second device's clock runs.
pub const SECOND_PPM: f64 = 50.0;

/// Only listed with `EDGEWISE_TEST_DEVICES` set: one with a small memory, one that fails.
pub const SHORT_ID: &str = "demo-short";
pub const FAILING_ID: &str = "demo-failing";
const SHORT_SAMPLES: u64 = 50_000;

pub fn is_demo(id: &str) -> bool {
    id == ID || id.starts_with("demo-")
}

const SECOND_RATES: [u64; 7] = [1_000_000, 2_000_000, 4_000_000, 5_000_000, 10_000_000, 20_000_000, 50_000_000];

fn second_info() -> DeviceInfo {
    DeviceInfo {
        id: SECOND_ID.into(),
        name: "Demo device 2".into(),
        analog: Some(analog_spec(&SECOND_RATES)),
        digital_limits: Some(limits(&SECOND_RATES, 0)),
        samplerates: SECOND_RATES.to_vec(),
        default_samplerate: 5_000_000,
        note: Some("The same signals, with its own clock".into()),
        ..info()
    }
}

pub fn infos() -> Vec<DeviceInfo> {
    let mut v = vec![info(), second_info(), super::demo_scope::info()];
    if std::env::var_os("EDGEWISE_TEST_DEVICES").is_some() {
        let test = |id: &str, name: &str, max| DeviceInfo { id: id.into(), name: name.into(), max_samples: max, note: None, ..second_info() };
        v.push(test(SHORT_ID, "Short demo", Some(SHORT_SAMPLES)));
        v.push(test(FAILING_ID, "Failing demo", None));
    }
    v
}

pub fn open(id: &str) -> Option<Box<dyn Driver>> {
    Some(match id {
        ID => Box::new(Demo::default()),
        SECOND_ID => Box::new(SecondDemo::default()),
        super::demo_scope::ID => Box::new(super::demo_scope::DemoScope::default()),
        SHORT_ID => Box::new(SecondDemo { memory: Some(SHORT_SAMPLES), ..Default::default() }),
        FAILING_ID => Box::new(SecondDemo { fails_after: Some(0.3), ..Default::default() }),
        _ => return None,
    })
}

struct SecondDemo {
    analog: AnalogSettings,
    digital: u64,
    /// Fills this many samples first and sends them afterwards.
    memory: Option<u64>,
    fails_after: Option<f64>,
    limit: u64,
}

impl Default for SecondDemo {
    fn default() -> Self {
        SecondDemo { analog: default_analog(), digital: ALL, memory: None, fails_after: None, limit: 0 }
    }
}

impl SecondDemo {
    /// Rate of the signal tables: enough for every rate offered.
    const TABLE_RATE: u64 = 100_000_000;
}

impl Driver for SecondDemo {
    fn channels(&self) -> usize {
        8
    }

    fn analog_channels(&self) -> Vec<String> {
        analog_names(&self.analog)
    }

    fn prepare(&mut self, settings: &DeviceStart) -> Result<(), String> {
        (self.analog, self.digital) = choose(second_info(), settings)?;
        Ok(())
    }

    fn recorded(&self) -> Option<u64> {
        Some(self.digital)
    }

    fn analog_samplerate(&self) -> Option<u64> {
        own_rate(&self.analog)
    }

    fn is_buffered(&self) -> bool {
        self.memory.is_some()
    }

    fn set_sample_limit(&mut self, limit: u64) {
        self.limit = limit;
    }

    fn acquire(&mut self, rate: u64, sink: &mut dyn FnMut(&[u8]) -> bool, stop: &AtomicBool, progress: &dyn Fn(&str)) -> Result<(), String> {
        self.acquire_mixed(rate, sink, &mut |_, _| {}, stop, progress)
    }

    #[cfg(target_arch = "wasm32")]
    fn acquire_mixed(&mut self, _: u64, _: &mut dyn FnMut(&[u8]) -> bool, _: &mut dyn FnMut(usize, &[f32]), _: &AtomicBool, _: &dyn Fn(&str)) -> Result<(), String> {
        Err("Not available in the web viewer".into())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn acquire_mixed(
        &mut self,
        rate: u64,
        sink: &mut dyn FnMut(&[u8]) -> bool,
        analog_sink: &mut dyn FnMut(usize, &[f32]),
        stop: &AtomicBool,
        _progress: &dyn Fn(&str),
    ) -> Result<(), String> {
        let digital = pattern(Self::TABLE_RATE);
        let mut analog = AnalogFeed::new(&self.analog, rate, Some(Self::TABLE_RATE), SECOND_LATE_S, SECOND_PPM);
        let total = self.memory.map(|m| if self.limit == 0 { m } else { self.limit.min(m) });
        let chunk = total.unwrap_or((rate / 100).max(1));
        // Table entries per sample: a slow clock leaves more time between samples.
        let step = Self::TABLE_RATE as f64 / rate as f64 * (1.0 + SECOND_PPM / 1e6);
        let late = SECOND_LATE_S * Self::TABLE_RATE as f64;
        let t0 = Instant::now();
        let mut sent = 0u64;
        while !stop.load(Ordering::Relaxed) {
            let at: Vec<usize> = (sent..sent + chunk).map(|n| (late + n as f64 * step) as u64 as usize % digital.len()).collect();
            sent += chunk;
            let due = Duration::from_secs_f64(sent as f64 / rate as f64);
            // A device with a memory sends nothing until it is full.
            while let Some(wait) = due.checked_sub(t0.elapsed()).filter(|_| !stop.load(Ordering::Relaxed)) {
                std::thread::sleep(wait.min(Duration::from_millis(50)));
            }
            analog.send(sent, analog_sink);
            if !sink(&at.iter().map(|&i| digital[i] & self.digital as u8).collect::<Vec<_>>()) || total.is_some() {
                break;
            }
            if self.fails_after.is_some_and(|s| due.as_secs_f64() >= s) {
                return Err("The demo device was unplugged".into());
            }
        }
        Ok(())
    }
}

/// Level changes per channel: (time in seconds, new level).
struct Wave {
    edges: [Vec<(f64, bool)>; 8],
}

impl Wave {
    fn set(&mut self, ch: usize, t: f64, v: bool) {
        self.edges[ch].push((t, v));
    }

    fn uart(&mut self, ch: usize, mut t: f64, baud: f64, msg: &[u8]) {
        let bt = 1.0 / baud;
        for &b in msg {
            self.set(ch, t, false);
            for i in 0..8 {
                self.set(ch, t + bt * (1 + i) as f64, b >> i & 1 == 1);
            }
            self.set(ch, t + bt * 9.0, true);
            t += bt * 11.0;
        }
    }

    /// I2C transaction: list of (is_read_addr, bytes) segments joined with repeated starts.
    fn i2c(&mut self, scl: usize, sda: usize, mut t: f64, hz: f64, segments: &[&[u8]], nack_last: bool) {
        let q = 1.0 / hz / 4.0;
        let mut total = 0usize;
        let count: usize = segments.iter().map(|s| s.len()).sum();
        for seg in segments {
            // (Repeated) start: SDA high, SCL high, SDA low, SCL low.
            self.set(sda, t, true);
            self.set(scl, t + q, true);
            self.set(sda, t + 2.0 * q, false);
            self.set(scl, t + 3.0 * q, false);
            t += 4.0 * q;
            for &b in seg.iter() {
                for bit in (0..8).rev() {
                    self.set(sda, t + q, b >> bit & 1 == 1);
                    self.set(scl, t + 2.0 * q, true);
                    self.set(scl, t + 4.0 * q, false);
                    t += 4.0 * q;
                }
                total += 1;
                // ACK low, except the master NACKs the final read byte.
                let nack = nack_last && total == count;
                self.set(sda, t + q, nack);
                self.set(scl, t + 2.0 * q, true);
                self.set(scl, t + 4.0 * q, false);
                t += 4.0 * q;
            }
        }
        self.set(sda, t + q, false);
        self.set(scl, t + 2.0 * q, true);
        self.set(sda, t + 3.0 * q, true);
    }

    fn spi(&mut self, pins: [usize; 4], mut t: f64, hz: f64, tx: &[u8], rx: &[u8]) {
        let [clk, mosi, miso, cs] = pins;
        let h = 0.5 / hz;
        self.set(cs, t, false);
        t += h * 2.0;
        for (a, b) in tx.iter().zip(rx) {
            for bit in (0..8).rev() {
                self.set(mosi, t, a >> bit & 1 == 1);
                self.set(miso, t, b >> bit & 1 == 1);
                self.set(clk, t + h, true);
                self.set(clk, t + 2.0 * h, false);
                t += 2.0 * h;
            }
            t += h * 2.0;
        }
        self.set(cs, t + h, true);
    }

    fn render(mut self, rate: u64) -> Vec<u8> {
        let n = (LOOP_SECS * rate as f64) as usize;
        let mut out = vec![0u8; n];
        for (ch, edges) in self.edges.iter_mut().enumerate() {
            edges.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut level = matches!(ch, 0 | 1 | 2 | 6); // idle-high lines
            let mut k = 0;
            for (i, s) in out.iter_mut().enumerate() {
                let t = i as f64 / rate as f64;
                while k < edges.len() && edges[k].0 <= t {
                    level = edges[k].1;
                    k += 1;
                }
                *s |= (level as u8) << ch;
            }
        }
        out
    }
}

pub(super) fn pattern(rate: u64) -> Vec<u8> {
    let mut w = Wave { edges: Default::default() };
    w.uart(0, 0.0010, 115_200.0, b"Hello from Edgewise!\r\n");
    w.uart(0, 0.0120, 115_200.0, b"temp=23.5C\r\n");
    w.i2c(1, 2, 0.0040, 400_000.0, &[&[0xA0, 0x10, 0xDE, 0xAD]], false);
    w.i2c(1, 2, 0.0065, 400_000.0, &[&[0xA0, 0x10], &[0xA1, 0xBE, 0xEF]], true);
    w.spi([3, 4, 5, 6], 0.0090, 2_000_000.0, &[0x9F, 0, 0, 0], &[0xFF, 0xEF, 0x40, 0x18]);
    w.spi([3, 4, 5, 6], 0.0160, 2_000_000.0, &[0x03, 0x00, 0x10, 0x00, 0, 0], &[0xFF; 6]);
    // PWM at 10 kHz with a duty sweep.
    let period = 1e-4;
    for i in 0..(LOOP_SECS / period) as usize {
        let t = i as f64 * period;
        let duty = 0.1 + 0.8 * (i as f64 / (LOOP_SECS / period));
        w.set(7, t, true);
        w.set(7, t + period * duty, false);
    }
    w.render(rate)
}

pub(super) fn analog_pattern(rate: u64) -> [Vec<f32>; 2] {
    let n = (LOOP_SECS * rate as f64) as usize;
    let mut rc = Vec::with_capacity(n);
    let mut sine = Vec::with_capacity(n);
    let mut v = 0.0f64;
    let period = 1e-4;
    let tau = 0.00018;
    let dt = 1.0 / rate as f64;
    let alpha = dt / (tau + dt);
    for i in 0..n {
        let t = i as f64 * dt;
        // A0: 3.3V RC-filtered envelope driven by a slow 250 Hz square wave + tiny ripple.
        let target = if (t % 0.004) < 0.002 { 3.3 } else { 0.0 };
        v += alpha * (target - v);
        let ripple = 0.06 * (2.0 * std::f64::consts::PI * (1.0 / period) * t).sin();
        rc.push((v + ripple) as f32);
        // A1: smooth 500 Hz sine wave centered at 1.65V (0.15V .. 3.15V).
        let s = 1.65 + 1.5 * (2.0 * std::f64::consts::PI * 500.0 * t).sin();
        sine.push(s as f32);
    }
    [rc, sine]
}

impl Driver for Demo {
    fn channels(&self) -> usize {
        8
    }

    fn analog_channels(&self) -> Vec<String> {
        analog_names(&self.analog)
    }

    fn prepare(&mut self, settings: &DeviceStart) -> Result<(), String> {
        (self.analog, self.digital) = choose(info(), settings)?;
        Ok(())
    }

    fn recorded(&self) -> Option<u64> {
        Some(self.digital)
    }

    fn analog_samplerate(&self) -> Option<u64> {
        own_rate(&self.analog)
    }

    fn acquire(
        &mut self,
        rate: u64,
        sink: &mut dyn FnMut(&[u8]) -> bool,
        stop: &AtomicBool,
        progress: &dyn Fn(&str),
    ) -> Result<(), String> {
        let mut noop = |_ch: usize, _s: &[f32]| {};
        self.acquire_mixed(rate, sink, &mut noop, stop, progress)
    }

    fn acquire_mixed(
        &mut self,
        rate: u64,
        sink: &mut dyn FnMut(&[u8]) -> bool,
        analog_sink: &mut dyn FnMut(usize, &[f32]),
        stop: &AtomicBool,
        _progress: &dyn Fn(&str),
    ) -> Result<(), String> {
        let mut buf = pattern(rate);
        buf.iter_mut().for_each(|s| *s &= self.digital as u8);
        let mut analog = AnalogFeed::new(&self.analog, rate, None, 0.0, 0.0);
        let chunk = ((rate / 100) as usize).max(1); // 10 ms
        #[cfg(not(target_arch = "wasm32"))]
        let t0 = Instant::now();
        let mut sent = 0u64;
        let mut pos = 0usize;
        let mut tmp = Vec::with_capacity(chunk);
        while !stop.load(Ordering::Relaxed) {
            tmp.clear();
            while tmp.len() < chunk {
                let take = (chunk - tmp.len()).min(buf.len() - pos);
                tmp.extend_from_slice(&buf[pos..pos + take]);
                pos = (pos + take) % buf.len();
            }
            sent += chunk as u64;
            analog.send(sent, analog_sink);
            if !sink(&tmp) {
                break;
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let due = Duration::from_secs_f64(sent as f64 / rate as f64);
                if let Some(wait) = due.checked_sub(t0.elapsed()) {
                    std::thread::sleep(wait);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn pattern_for_test(rate: u64) -> Vec<u8> {
    pattern(rate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Capture;
    use crate::decoders::*;

    #[test]
    fn demo_pattern_decodes() {
        let rate = 20_000_000;
        let cap = Capture::new(rate, 8);
        cap.append(&pattern(rate));
        let s = cap.snapshot();
        let no = AtomicBool::new(false);
        let text = |cfg: DecoderConfig, row: usize| -> Vec<String> {
            cfg.decode(&s, &no)[row].iter().map(|a| a.text.clone()).collect()
        };
        let uart = text(DecoderConfig::Uart(UartConfig { format: Format::Ascii, ..Default::default() }), 0);
        assert_eq!(uart[..5].join(""), "Hello");
        assert_eq!(uart[5], "SP");
        let i2c = text(DecoderConfig::I2c(I2cConfig { scl: 1, sda: 2, format: Format::Hex }), 0);
        assert_eq!(i2c, ["Write 0x50", "0x10", "0xDE", "0xAD", "Write 0x50", "0x10", "Read 0x50", "0xBE", "0xEF"]);
        let spi = SpiConfig { clk: 3, mosi: Some(4), miso: Some(5), cs: Some(6), ..Default::default() };
        let miso = text(DecoderConfig::Spi(spi), 1);
        assert_eq!(miso[..4], ["0xFF", "0xEF", "0x40", "0x18"]);
    }

    #[test]
    fn channel_limits_are_kept() {
        let one = AnalogSettings { channels: vec![1], samplerate: 0, trigger: None, scope: vec![] };
        let none = AnalogSettings { channels: vec![], samplerate: 0, trigger: None, scope: vec![] };
        let pick = |rate, analog: &AnalogSettings, wanted: Option<&[u8]>| info().choose_digital(rate, analog, wanted);
        assert_eq!(pick(20_000_000, &default_analog(), None), Ok(0xff));
        assert_eq!(pick(200_000_000, &none, None), Ok(0x0f));
        assert_eq!(pick(200_000_000, &one, None), Ok(0x07));
        assert_eq!(pick(200_000_000, &one, Some(&[7, 0, 3])), Ok(0x89));
        assert!(pick(200_000_000, &one, Some(&[0, 1, 2, 3])).unwrap_err().contains("At most 3"));
        assert_eq!(pick(200_000_000, &one, Some(&[])), Ok(0));
        assert!(pick(20_000_000, &none, Some(&[])).is_err());
        assert!(pick(20_000_000, &none, Some(&[8])).unwrap_err().contains("D8"));
        let mut tight = info();
        tight.analog.as_mut().unwrap().alone = vec![0; 5];
        assert!(tight.choose_digital(20_000_000, &one, Some(&[])).unwrap_err().contains("At most 0 analog"));
    }

    #[test]
    fn analog_rates_leave_the_signals_in_place() {
        // The sine crosses its middle upwards every 2 ms, whatever rate it is recorded at.
        for id in [ID, SECOND_ID] {
            for rate in analog_spec(&[]).samplerates {
                let mut dev = open(id).unwrap();
                dev.prepare(&DeviceStart { analog: Some(AnalogSettings { channels: vec![1], samplerate: rate, trigger: None, scope: vec![] }), ..Default::default() }).unwrap();
                assert_eq!(dev.analog_channels(), ["A1 (Sine)"]);
                let digital = 4_000_000u64;
                let (mut volts, mut seen) = (Vec::new(), 0usize);
                let mut sink = |d: &[u8]| {
                    seen += d.len();
                    seen < 80_000
                };
                dev.acquire_mixed(digital, &mut sink, &mut |ch, v| if ch == 0 { volts.extend_from_slice(v) }, &AtomicBool::new(false), &|_| {}).unwrap();
                let own = dev.analog_samplerate().unwrap_or(digital) as f64;
                assert_eq!(volts.len(), (seen as f64 / digital as f64 * own).ceil() as usize, "{id} at {rate}");
                let rise = volts.windows(2).position(|w| w[0] < 1.65 && w[1] >= 1.65).unwrap() as f64 / own;
                let want = if id == ID { 0.002 } else { 0.004 - SECOND_LATE_S };
                assert!((rise - want).abs() < 2.0 / own + 1e-6, "{id} at {rate}: {rise}");
            }
        }
        let bad = DeviceStart { analog: Some(AnalogSettings { channels: vec![0], samplerate: 7, trigger: None, scope: vec![] }), ..Default::default() };
        assert!(Demo::default().prepare(&bad).unwrap_err().contains("7 Hz"));
    }
}
