//! Synthetic oscilloscope: a small memory, its own trigger and an adjustable input stage,
//! looking at the signals of the demo device.

use super::demo::{analog_pattern, pattern, LOOP_SECS};
use super::{VoltageThresholdSpec, AnalogSettings, AnalogSpec, Block, BlockRequest, BlockState, Coupling, DeviceInfo, Driver, ScopeChannel, ScopeSpec};
use crate::engine::DeviceStart;
use std::sync::atomic::AtomicBool;

pub const ID: &str = "demo-scope";
const MEMORY: u64 = 500_000;
const RATES: [u64; 6] = [1_000_000, 5_000_000, 20_000_000, 50_000_000, 100_000_000, 200_000_000];
/// Rate of the signal tables.
#[cfg(not(target_arch = "wasm32"))]
const TABLE_RATE: u64 = 100_000_000;
/// Steps of the converter per division.
#[cfg(not(target_arch = "wasm32"))]
const CODES_PER_DIV: f64 = 25.0;

pub fn info() -> DeviceInfo {
    DeviceInfo {
        id: ID.into(),
        name: "Demo oscilloscope".into(),
        samplerates: RATES.to_vec(),
        default_samplerate: 20_000_000,
        note: Some("The demo signals, with a small memory and its own trigger".into()),
        max_samples: Some(MEMORY),
        analog: Some(analog_spec()),
        digital_limits: None,
        voltage_threshold: Some(VoltageThresholdSpec { min: 0.6, max: 2.5, step: 0.1, default: 1.5, choices: Some(&[0.6, 1.5, 2.5]) }),
        ..super::demo::info()
    }
}

fn analog_spec() -> AnalogSpec {
    AnalogSpec {
        channels: vec!["CH1 (RC)".into(), "CH2 (Sine)".into()],
        samplerates: vec![0],
        default_samplerate: 0,
        default_channels: vec![0, 1],
        // The fastest rate takes both converters for one input, as on real oscilloscopes.
        digital: vec![(1..=2).map(|n| RATES.iter().map(|&r| if n == 2 && r > 100_000_000 { 0 } else { 8 }).collect()).collect()],
        alone: vec![2],
        scope: Some(ScopeSpec { ranges_mv: vec![50, 100, 200, 500, 1000, 2000, 5000], default_range_mv: 1000 }),
    }
}

/// The signals as the inputs see them.
#[cfg(not(target_arch = "wasm32"))]
struct Signals {
    digital: Vec<u8>,
    analog: [Vec<f32>; 2],
    mean: [f64; 2],
}

#[cfg(not(target_arch = "wasm32"))]
impl Signals {
    fn new() -> Signals {
        let analog = analog_pattern(TABLE_RATE);
        let mean = [0, 1].map(|i| analog[i].iter().map(|&v| v as f64).sum::<f64>() / analog[i].len() as f64);
        Signals { digital: pattern(TABLE_RATE), analog, mean }
    }

    /// The voltage at the probe's tip as the converter measures it, in steps and within its range.
    fn volts(&self, input: usize, at: usize, c: &ScopeChannel) -> f32 {
        let v = self.analog[input][at] as f64;
        let v = match c.coupling {
            Coupling::Dc => v,
            Coupling::Ac => v - self.mean[input],
            Coupling::Gnd => 0.0,
        };
        let step = c.range_mv as f64 * c.probe / 1000.0 / CODES_PER_DIV;
        ((v / step).round().clamp(-128.0, 127.0) * step) as f32
    }
}

pub struct DemoScope {
    analog: AnalogSettings,
    /// Inputs whose signal went beyond the range in the last capture.
    clipped: Vec<u8>,
    #[cfg(not(target_arch = "wasm32"))]
    signals: Option<Signals>,
    #[cfg(not(target_arch = "wasm32"))]
    epoch: std::time::Instant,
}

impl Default for DemoScope {
    fn default() -> Self {
        DemoScope {
            analog: analog_spec().choose(None).unwrap_or_default(),
            clipped: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            signals: None,
            #[cfg(not(target_arch = "wasm32"))]
            epoch: std::time::Instant::now(),
        }
    }
}

impl Driver for DemoScope {
    fn channels(&self) -> usize {
        8
    }

    fn prepare(&mut self, settings: &DeviceStart) -> Result<(), String> {
        let analog = analog_spec().choose(settings.analog.as_ref())?;
        info().choose_digital(settings.samplerate, &analog, None)?;
        self.analog = analog;
        // Takes a moment, which would otherwise delay the first capture.
        #[cfg(not(target_arch = "wasm32"))]
        self.signals.get_or_insert_with(Signals::new);
        Ok(())
    }

    fn analog_channels(&self) -> Vec<String> {
        let names = analog_spec().channels;
        self.analog.channels.iter().map(|&c| names[c as usize].clone()).collect()
    }

    fn notice(&self) -> Option<String> {
        let names: Vec<String> = self.clipped.iter().map(|c| format!("A{c}")).collect();
        match &names[..] {
            [] => None,
            [one] => Some(format!("{one} goes beyond its range. Choose more volts per division.")),
            _ => Some(format!("{} go beyond their range. Choose more volts per division.", names.join(" and "))),
        }
    }

    fn block_mode(&self) -> bool {
        true
    }

    fn check_block(&self, request: &BlockRequest) -> Result<(), String> {
        if !RATES.contains(&request.settings.samplerate) {
            return Err(format!("The demo oscilloscope has no sample rate of {} Hz", request.settings.samplerate));
        }
        if request.settings.sample_limit > MEMORY {
            return Err(format!("The demo oscilloscope records up to {MEMORY} samples. Choose a shorter duration or a lower sample rate."));
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn capture_block(
        &mut self,
        request: &BlockRequest,
        stop: &AtomicBool,
        on: &dyn Fn(BlockState),
        _progress: &dyn Fn(&str),
    ) -> Result<Option<Block>, String> {
        use crate::capture::Capture;
        use crate::trigger::Feeder;
        use std::sync::atomic::Ordering;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        self.check_block(request)?;
        let DeviceStart { samplerate, sample_limit, trigger, pulse_trigger, analog: wanted, .. } = request.settings;
        let rate = *samplerate as f64;
        let len = if *sample_limit == 0 { MEMORY } else { *sample_limit };
        let level = wanted.as_ref().and_then(|a| a.trigger);
        let armed = !trigger.is_empty() || pulse_trigger.is_some() || level.is_some();

        let signals = self.signals.get_or_insert_with(Signals::new);
        let t0 = Instant::now();
        // Where in the endless signals the first sample falls.
        let phase = (t0 - self.epoch).as_secs_f64() * TABLE_RATE as f64;
        let step = TABLE_RATE as f64 / rate;
        let at = |n: u64| (phase + n as f64 * step) as u64 as usize % signals.digital.len();
        // False when interrupted.
        let wait_for = |samples: f64| {
            let due = Duration::from_secs_f64(samples / rate);
            while let Some(wait) = due.checked_sub(t0.elapsed()) {
                if stop.load(Ordering::Relaxed) {
                    return false;
                }
                std::thread::sleep(wait.min(Duration::from_millis(5)));
            }
            !stop.load(Ordering::Relaxed)
        };

        let memory = Arc::new(Capture::new(*samplerate, 8));
        let names: Vec<String> = self.analog.channels.iter().map(|c| c.to_string()).collect();
        if !names.is_empty() {
            memory.set_analog_channels(names, "V");
        }
        let mut feeder = Feeder::with_pulse(memory.clone(), 1, len, trigger, pulse_trigger.as_ref(), request.pretrigger, 0);
        if let Some(t) = level {
            let i = self.analog.channels.iter().position(|&c| c == t.channel).ok_or("The trigger's input is switched off")?;
            feeder.trigger_on_analog(i, t.rising, t.level);
        }
        let samples = |feeder: &mut Feeder, from: u64, to: u64| -> Vec<u8> {
            for (i, &input) in self.analog.channels.iter().enumerate() {
                let c = &self.analog.scope[input as usize];
                feeder.stage_analog(i, &(from..to).map(|n| signals.volts(input as usize, at(n), c)).collect::<Vec<_>>());
            }
            (from..to).map(|n| signals.digital[at(n)]).collect()
        };

        on(BlockState::Started);
        let mut sent = 0;
        if armed {
            // The part before the trigger fills first.
            let pre = (len as f64 * request.pretrigger) as u64;
            if pre > 0 {
                let d = samples(&mut feeder, 0, pre);
                // What would trigger in here comes too early.
                let mut from = 0;
                while let Some(i) = feeder.find(&d, from) {
                    from = i + 1;
                }
                feeder.hold(&d);
                sent = pre;
            }
            if !wait_for(pre as f64) {
                return Ok(None);
            }
            on(BlockState::Armed);
        }
        let mut waiting = armed;
        // The signals repeat, so what doesn't come within two rounds never does.
        let give_up = sent + (2.0 * LOOP_SECS * rate) as u64;
        loop {
            if waiting && sent >= give_up {
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Ok(None);
            }
            let chunk = len.clamp(1_000, 50_000);
            let d = samples(&mut feeder, sent, sent + chunk);
            let more = feeder.push(&d);
            if waiting && !feeder.armed() {
                waiting = false;
                let trigger = feeder.start() + feeder.trigger_at().unwrap_or(0);
                if !wait_for(trigger as f64) {
                    return Ok(None);
                }
                on(BlockState::Triggered);
            }
            sent += chunk;
            if !more {
                break;
            }
            if stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
        }
        if !wait_for((feeder.start() + len) as f64) {
            return Ok(None);
        }
        let s = memory.snapshot();
        let analog: Vec<Vec<f32>> = (0..self.analog.channels.len()).map(|ch| s.analog.samples(ch, 0, s.len)).collect();
        self.clipped = self.analog.channels.iter().zip(&analog).filter(|(&i, v)| {
            let c = &self.analog.scope[i as usize];
            let most = (127.0 * c.range_mv as f64 * c.probe / 1000.0 / CODES_PER_DIV) as f32;
            v.iter().any(|v| v.abs() >= most)
        }).map(|(&i, _)| i).collect();
        Ok(Some(Block {
            digital: (0..s.len).map(|i| s.get(i) as u8).collect(),
            analog,
            trigger: feeder.trigger_at(),
        }))
    }

    fn acquire(&mut self, _: u64, _: &mut dyn FnMut(&[u8]) -> bool, _: &AtomicBool, _: &dyn Fn(&str)) -> Result<(), String> {
        Err("The demo oscilloscope doesn't stream its samples".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::AnalogTrigger;

    fn capture(analog: AnalogSettings, samplerate: u64, sample_limit: u64) -> Result<Block, String> {
        let settings = DeviceStart { samplerate, sample_limit, analog: Some(analog), ..Default::default() };
        let mut scope = DemoScope::default();
        scope.prepare(&settings)?;
        let states = std::cell::RefCell::new(Vec::new());
        let request = BlockRequest { settings: &settings, pretrigger: 0.25 };
        scope.check_block(&request)?;
        let block = scope.capture_block(&request, &AtomicBool::new(false), &|s| states.borrow_mut().push(s), &|_| {})?.unwrap();
        let all = [BlockState::Started, BlockState::Armed, BlockState::Triggered];
        assert_eq!(states.into_inner(), if block.trigger.is_some() { &all[..] } else { &all[..1] });
        Ok(block)
    }

    fn sine(c: ScopeChannel, level: Option<f64>) -> AnalogSettings {
        AnalogSettings {
            channels: vec![1],
            samplerate: 0,
            trigger: level.map(|level| AnalogTrigger { channel: 1, rising: true, level }),
            scope: vec![c; 2],
        }
    }

    const PLAIN: ScopeChannel = ScopeChannel { range_mv: 1000, coupling: Coupling::Dc, probe: 1.0 };

    #[test]
    fn it_triggers_in_its_own_memory() {
        let b = capture(sine(PLAIN, Some(2.4)), 1_000_000, 4_000).unwrap();
        assert_eq!((b.digital.len(), b.analog.len(), b.analog[0].len(), b.trigger), (4_000, 1, 4_000, Some(1_000)));
        assert!(b.analog[0][999] < 2.4 && b.analog[0][1_000] >= 2.4);
        assert!(b.digital.iter().any(|&d| d != b.digital[0]));
        assert_eq!(capture(sine(PLAIN, None), 1_000_000, 0).unwrap().digital.len() as u64, MEMORY);
    }

    #[test]
    fn the_input_stage_shapes_the_signal() {
        let span = |c| {
            let b = capture(sine(c, None), 1_000_000, 4_000).unwrap();
            let of = |f: fn(f32, f32) -> f32| b.analog[0].iter().copied().reduce(f).unwrap();
            (of(f32::min), of(f32::max))
        };
        let near = |(a, b): (f32, f32), (c, d): (f32, f32)| assert!((a - c).abs() < 0.045 && (b - d).abs() < 0.045, "{a} {b}");
        near(span(PLAIN), (0.15, 3.15));
        near(span(ScopeChannel { coupling: Coupling::Ac, ..PLAIN }), (-1.5, 1.5));
        near(span(ScopeChannel { coupling: Coupling::Gnd, ..PLAIN }), (0.0, 0.0));
        // Too sensitive a range cuts the signal off, unless the probe divides it.
        near(span(ScopeChannel { range_mv: 200, ..PLAIN }), (0.15, 1.016));
        near(span(ScopeChannel { range_mv: 200, probe: 10.0, ..PLAIN }), (0.15, 3.15));
    }

    #[test]
    fn it_refuses_what_it_cant_do() {
        let both = AnalogSettings { channels: vec![0, 1], ..sine(PLAIN, None) };
        assert!(capture(both, 200_000_000, 100).err().unwrap().contains("Too many analog"));
        assert_eq!(capture(sine(PLAIN, None), 200_000_000, 100).unwrap().digital.len(), 100);
        assert!(capture(sine(PLAIN, None), 1_000_000, MEMORY + 1).err().unwrap().contains("up to 500000 samples"));
        assert!(capture(sine(ScopeChannel { range_mv: 7, ..PLAIN }, None), 1_000_000, 100).err().unwrap().contains("7 mV"));
        assert!(capture(sine(ScopeChannel { probe: 0.0, ..PLAIN }, None), 1_000_000, 100).err().unwrap().contains("probe"));
    }
}
