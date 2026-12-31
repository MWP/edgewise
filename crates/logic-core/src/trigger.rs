//! Software trigger: holds a pre-trigger ring until the condition matches,
//! then forwards everything into the capture up to the sample limit.
//! Supports multi-channel edge/level conditions AND optional pulse-width
//! (glitch `< duration` or timeout `> duration`) triggering, or instead of
//! those an analog channel crossing a level.
//!
//! The ring is kept as capture chunks, summaries and all, so when the trigger
//! fires they are handed to the capture as they are, without copying.

use crate::analog::AnalogTiming;
use crate::capture::{append_chunks, channel_mask, read_sample, Capture, Chunk};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Condition {
    Rising,
    Falling,
    Edge,
    High,
    Low,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TriggerTerm {
    pub channel: u8,
    pub condition: Condition,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PulseMode {
    Less,
    Greater,
}

/// Trigger on a high or low pulse narrower than (`less`) or wider than (`greater`) `duration_s`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PulseTrigger {
    pub channel: u8,
    pub high: bool,
    pub mode: PulseMode,
    pub duration_s: f64,
}

#[derive(Default, Clone, Copy)]
struct Masks {
    high: u64,
    low: u64,
    rising: u64,
    falling: u64,
    edge: u64,
}

impl Masks {
    fn from(terms: &[TriggerTerm]) -> Masks {
        let mut m = Masks::default();
        for t in terms {
            let b = channel_mask(t.channel);
            if b == 0 {
                continue;
            }
            match t.condition {
                Condition::High => m.high |= b,
                Condition::Low => m.low |= b,
                Condition::Rising => m.rising |= b,
                Condition::Falling => m.falling |= b,
                Condition::Edge => m.edge |= b,
            }
        }
        m
    }

    #[inline]
    fn matches(&self, prev: u64, v: u64) -> bool {
        v & self.high == self.high
            && !v & self.low == self.low
            && !prev & v & self.rising == self.rising
            && prev & !v & self.falling == self.falling
            && (prev ^ v) & self.edge == self.edge
    }
}

struct PulseState {
    mask: u64,
    high: bool,
    mode: PulseMode,
    threshold: u64,
    in_pulse: bool,
    run: u64,
    saw_idle: bool,
}

impl PulseState {
    fn new(p: &PulseTrigger, samplerate: u64) -> PulseState {
        let threshold = (p.duration_s.max(0.0) * samplerate as f64).round().max(1.0) as u64;
        PulseState {
            mask: channel_mask(p.channel),
            high: p.high,
            mode: p.mode,
            threshold,
            in_pulse: false,
            run: 0,
            saw_idle: false,
        }
    }

    #[inline]
    fn step(&mut self, v: u64) -> bool {
        if self.mask == 0 {
            return false;
        }
        let active = (v & self.mask != 0) == self.high;
        if active {
            if !self.in_pulse {
                if self.saw_idle || self.mode == PulseMode::Greater {
                    self.in_pulse = true;
                    self.run = 1;
                }
            } else {
                self.run += 1;
            }
            self.mode == PulseMode::Greater && self.in_pulse && self.run >= self.threshold
        } else {
            self.saw_idle = true;
            if self.in_pulse {
                let hit = self.mode == PulseMode::Less && self.run >= 1 && self.run < self.threshold;
                self.in_pulse = false;
                self.run = 0;
                return hit;
            }
            false
        }
    }
}

/// How far a signal has to be on the other side of the level before it can trigger, in volts.
/// More than the noise of a steady input.
pub const ANALOG_HYSTERESIS_V: f32 = 0.03;

/// Waits for an analog channel to cross a level.
struct AnalogEdge {
    /// Position among the staged channels.
    channel: usize,
    rising: bool,
    level: f32,
    /// The signal was on the other side.
    ready: bool,
    /// The latest value looked at, and the number of the next one.
    last: f32,
    next: u64,
}

impl AnalogEdge {
    /// Looks at the samples numbered below `end`. Returns where the level was crossed,
    /// with a fraction.
    fn find(&mut self, q: &AnalogQueue, end: u64) -> Option<f64> {
        // Upside down, a falling edge is a rising one.
        let sign = if self.rising { 1.0 } else { -1.0 };
        let level = self.level * sign;
        let from = self.next.max(q.base);
        let end = end.min(q.base + q.samples.len() as u64);
        if from >= end {
            return None;
        }
        for (i, v) in (from..end).zip(q.samples.range((from - q.base) as usize..(end - q.base) as usize)) {
            let v = v * sign;
            let last = std::mem::replace(&mut self.last, v);
            if v <= level - ANALOG_HYSTERESIS_V {
                self.ready = true;
            } else if self.ready && v >= level {
                self.ready = false;
                self.next = i + 1;
                return Some(i as f64 - ((v - level) / (v - last).max(f32::MIN_POSITIVE)).clamp(0.0, 1.0) as f64);
            }
        }
        self.next = end;
        None
    }
}


/// Most memory the pre-trigger ring may use when there is no sample limit.
pub const PRETRIGGER_CAP_BYTES: u64 = 64 * 1024 * 1024;

/// Samples to keep before the trigger for `time` seconds (clamped to 0–1 s)
/// at `samplerate` with `unit` bytes per sample, and whether the memory cap cut it.
pub fn pretrigger_samples(time: f64, samplerate: u64, unit: usize) -> (u64, bool) {
    let want = (time.clamp(0.0, 1.0) * samplerate as f64).round() as u64;
    let cap = PRETRIGGER_CAP_BYTES / unit as u64;
    (want.min(cap), want > cap)
}

/// Analog samples of one channel that aren't in the capture yet. `base` counts the
/// samples that came before them.
#[derive(Default)]
struct AnalogQueue {
    samples: VecDeque<f32>,
    base: u64,
}

impl AnalogQueue {
    fn drop_before(&mut self, index: u64) {
        let n = index.saturating_sub(self.base).min(self.samples.len() as u64);
        self.samples.drain(..n as usize);
        self.base += n;
    }
}

pub struct Feeder {
    capture: Arc<Capture>,
    unit: usize,
    limit: u64,
    written: u64,
    masks: Option<Masks>,
    pulse: Option<PulseState>,
    analog_edge: Option<AnalogEdge>,
    pre_samples: usize,
    /// Latest samples while waiting; all chunks but the last are full. Holds
    /// fewer than `pre_samples` plus one chunk.
    ring: Vec<Arc<Chunk>>,
    ring_len: usize,
    analog: Vec<AnalogQueue>,
    /// Where analog samples lie, counting digital samples since the device started.
    timing: AnalogTiming,
    /// `seen` count at the capture's first sample, once known.
    origin: Option<u64>,
    prev: Option<u64>,
    trigger_at: Option<u64>,
    /// Waits for a trigger on another device.
    follows: bool,
    /// Samples kept in the ring beyond `pre_samples`.
    slack: usize,
    /// Digital samples pushed before the current block.
    seen: u64,
    start: u64,
}

impl Feeder {
    /// `pre` is the fraction of `limit` kept before the trigger point;
    /// with no limit, `pre_unlimited` samples are kept instead.
    pub fn new(capture: Arc<Capture>, unit: usize, limit: u64, terms: &[TriggerTerm], pre: f64, pre_unlimited: u64) -> Feeder {
        Self::with_pulse(capture, unit, limit, terms, None, pre, pre_unlimited)
    }

    pub fn with_pulse(
        capture: Arc<Capture>,
        unit: usize,
        limit: u64,
        terms: &[TriggerTerm],
        pulse: Option<&PulseTrigger>,
        pre: f64,
        pre_unlimited: u64,
    ) -> Feeder {
        let rate = capture.snapshot().meta.samplerate;
        let timing = capture.analog_timing();
        let masks = (!terms.is_empty()).then(|| Masks::from(terms));
        let pulse = pulse.map(|p| PulseState::new(p, rate));
        let pre_samples = if limit == 0 { pre_unlimited } else { (limit as f64 * pre.clamp(0.0, 0.99)) as u64 };
        Feeder {
            capture,
            unit,
            limit,
            written: 0,
            masks,
            pulse,
            analog_edge: None,
            pre_samples: pre_samples as usize,
            ring: Vec::new(),
            ring_len: 0,
            analog: Vec::new(),
            timing,
            origin: None,
            prev: None,
            trigger_at: None,
            follows: false,
            slack: 0,
            seen: 0,
            start: 0,
        }
    }

    /// Wait for the analog channel staged as `channel` to cross `level` volts instead.
    pub fn trigger_on_analog(&mut self, channel: usize, rising: bool, level: f64) {
        (self.masks, self.pulse) = (None, None);
        self.analog_edge = Some(AnalogEdge { channel, rising, level: level as f32, ready: false, last: 0.0, next: 0 });
    }

    /// Stage analog samples before the `push()` of the digital samples covering the same
    /// time. Both are cut at the same moments, whatever their sample rates.
    pub fn stage_analog(&mut self, channel: usize, samples: &[f32]) {
        if self.analog.len() <= channel {
            self.analog.resize_with(channel + 1, AnalogQueue::default);
        }
        self.analog[channel].samples.extend(samples);
    }

    /// Drops `n` digital samples that aren't kept, and the analog samples staged for that time.
    pub fn discard(&mut self, n: u64) {
        self.timing.offset -= n as f64;
        self.drop_analog_before(0);
    }

    fn drop_analog_before(&mut self, index: u64) {
        let first = self.timing.first_at(index);
        for q in &mut self.analog {
            q.drop_before(first);
        }
    }

    /// Fix the moment the capture starts, as a count of digital samples since the device
    /// started, and place the analog samples kept on the capture's own timeline.
    fn start_analog(&mut self, origin: u64) {
        self.origin = Some(origin);
        let first = self.timing.first_at(origin);
        let offset = self.timing.offset + first as f64 * self.timing.step - origin as f64;
        self.capture.set_analog_timing(AnalogTiming { offset, ..self.timing });
        for q in &mut self.analog {
            q.drop_before(first);
        }
    }

    /// Store the analog samples that lie within the digital samples written so far.
    /// Later ones wait for the next block.
    fn write_analog(&mut self) {
        let Some(origin) = self.origin else { return };
        let (first, end) = (self.timing.first_at(origin), self.timing.first_at(origin + self.written));
        for (ch, q) in self.analog.iter_mut().enumerate() {
            q.drop_before(first);
            let n = end.saturating_sub(q.base).min(q.samples.len() as u64) as usize;
            let (a, b) = q.samples.as_slices();
            let split = n.min(a.len());
            for part in [&a[..split], &b[..n - split]] {
                if !part.is_empty() {
                    self.capture.append_analog(ch, part);
                }
            }
            q.drop_before(q.base + n as u64);
        }
    }

    /// Samples kept before the trigger, once it has fired.
    pub fn trigger_at(&self) -> Option<u64> {
        self.trigger_at
    }

    pub fn armed(&self) -> bool {
        self.masks.is_some() || self.pulse.is_some() || self.analog_edge.is_some() || self.follows
    }

    #[inline]
    fn sample(&self, data: &[u8], i: usize) -> u64 {
        read_sample(data, self.unit, i)
    }

    fn write(&mut self, data: &[u8]) -> bool {
        let room = if self.limit == 0 { u64::MAX } else { self.limit - self.written };
        let n = ((data.len() / self.unit) as u64).min(room) as usize;
        self.capture.append(&data[..n * self.unit]);
        self.written += n as u64;
        self.limit == 0 || self.written < self.limit
    }

    /// Add samples to the ring, then drop the oldest chunks the pre-trigger
    /// window no longer reaches.
    fn buffer(&mut self, data: &[u8]) {
        self.ring_len += append_chunks(&mut self.ring, self.unit, data) as usize;
        let keep = self.pre_samples + self.slack;
        let mut stale = 0;
        while stale < self.ring.len() && self.ring_len - self.ring[stale].len() >= keep {
            self.ring_len -= self.ring[stale].len();
            stale += 1;
        }
        self.ring.drain(..stale);
    }

    /// Returns false once the capture is complete.
    pub fn push(&mut self, data: &[u8]) -> bool {
        if !self.armed() {
            if self.origin.is_none() {
                self.start_analog(0);
            }
            let more = self.write(data);
            self.write_analog();
            self.seen += (data.len() / self.unit) as u64;
            return more;
        }
        match self.find(data, 0) {
            Some(i) => self.fire(data, self.seen + i as u64, true),
            None => self.hold(data),
        }
    }

    /// Index in `data`, not before `from`, at which this device's own conditions are met.
    /// A search has to go on where the last one ended.
    pub fn find(&mut self, data: &[u8], from: usize) -> Option<usize> {
        if let Some(edge) = &mut self.analog_edge {
            let n = (data.len() / self.unit) as u64;
            let at = edge.find(self.analog.get(edge.channel)?, self.timing.first_at(self.seen + n)).filter(|_| n > 0)?;
            // The crossing can lie just before this block, between two analog samples.
            let sample = (self.timing.offset + at * self.timing.step).round().max(0.0) as u64;
            return Some(sample.saturating_sub(self.seen).min(n - 1) as usize);
        }
        if self.masks.is_none() && self.pulse.is_none() {
            return None;
        }
        for i in from..data.len() / self.unit {
            let v = self.sample(data, i);
            let mask_ok = match self.masks {
                Some(m) => match self.prev {
                    Some(p) => m.matches(p, v),
                    None => (m.rising | m.falling | m.edge) == 0 && m.matches(v, v),
                },
                None => true,
            };
            let pulse_ok = match self.pulse.as_mut() {
                Some(ps) => ps.step(v),
                None => true,
            };
            self.prev = Some(v);
            if mask_ok && pulse_ok {
                return Some(i);
            }
        }
        None
    }

    /// Keeps a block in the ring while waiting.
    pub fn hold(&mut self, data: &[u8]) -> bool {
        let n = data.len() / self.unit;
        self.buffer(&data[..n * self.unit]);
        self.seen += n as u64;
        self.drop_analog_before(self.seen.saturating_sub((self.pre_samples + self.slack) as u64));
        true
    }

    /// Starts the capture for a trigger at stream index `at`, which may lie in the ring or in `data`
    /// but not after it. `own` is false when another device triggered.
    pub fn fire(&mut self, data: &[u8], at: u64, own: bool) -> bool {
        self.masks = None;
        self.pulse = None;
        self.analog_edge = None;
        self.follows = false;
        let cut = at.saturating_sub(self.seen) as usize * self.unit;
        self.buffer(&data[..cut]);
        let ring_end = at.max(self.seen);
        let ring_start = ring_end - self.ring_len as u64;
        // Whole chunks are dropped from the ring, but the analog queues hold no more than this.
        let held = self.seen.saturating_sub((self.pre_samples + self.slack) as u64);
        let start = at.saturating_sub(self.pre_samples as u64).max(ring_start).max(held);
        let before = at.saturating_sub(start);
        self.trigger_at = Some(before);
        if own {
            self.capture.set_trigger(Some(before));
        }
        self.start = start;
        self.ring_len = 0;
        let ring = std::mem::take(&mut self.ring);
        let origin = (start - ring_start) as usize;
        let kept = ring_end - start;
        if self.limit > 0 && kept > self.limit {
            // Another device triggered so long ago that the ring holds more than the whole capture.
            let mut skip = origin * self.unit;
            for c in &ring {
                let b = c.bytes();
                if skip < b.len() {
                    self.write(&b[skip..]);
                }
                skip = skip.saturating_sub(b.len());
            }
        } else {
            self.capture.adopt(ring, origin);
            self.written = kept;
        }
        let more = self.write(&data[cut..]);
        self.start_analog(start);
        self.write_analog();
        self.seen += (data.len() / self.unit) as u64;
        more
    }

    /// Lets another device's trigger start this capture too. `slack` more samples are kept, as
    /// this device's data may be ahead of the one that triggers.
    pub fn follow_others(&mut self, slack: usize) {
        self.follows = true;
        self.slack = slack;
    }

    /// Samples received so far.
    pub fn seen(&self) -> u64 {
        self.seen
    }

    /// Index of the first kept one among the samples received.
    pub fn start(&self) -> u64 {
        self.start
    }

    #[cfg(test)]
    fn ring_samples(&self) -> usize {
        self.ring.iter().map(|c| c.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slower_analog_is_cut_at_the_same_moments() {
        // The analog value is the time it was taken at, in digital samples.
        for step in [8.0, 1.6, 640.0] {
            let total = 20_000usize;
            let ana: Vec<f32> = (0..(total as f64 / step) as usize).map(|i| (i as f64 * step) as f32).collect();
            for (trigger, block) in [(None, 1000usize), (Some(9001usize), 1000), (Some(9001), 37), (Some(3), 1000)] {
                let cap = Arc::new(Capture::new(1000, 8));
                cap.set_analog_channels(vec!["A0".into(), "A1".into()], "V");
                cap.set_analog_timing(AnalogTiming { step, offset: 0.0 });
                let terms: Vec<_> = trigger.iter().map(|_| TriggerTerm { channel: 0, condition: Condition::Rising }).collect();
                let mut f = Feeder::new(cap.clone(), 1, 5000, &terms, 0.25, 0);
                let mut sent = 0;
                for start in (0..total).step_by(block) {
                    let end = (start + block).min(total);
                    let upto = ((end as f64 / step).ceil() as usize).min(ana.len());
                    f.stage_analog(0, &ana[sent..upto]);
                    f.stage_analog(1, &ana[sent..upto]);
                    sent = upto;
                    let dig: Vec<u8> = (start..end).map(|i| trigger.is_some_and(|t| i >= t) as u8).collect();
                    if !f.push(&dig) {
                        break;
                    }
                }
                let s = cap.snapshot();
                assert_eq!(s.len, 5000);
                let origin = trigger.map_or(0, |t| t - s.meta.trigger.unwrap() as usize) as f64;
                let t = s.analog.timing();
                assert!((0.0..step).contains(&t.offset), "{t:?}");
                for ch in 0..2 {
                    let vals = s.analog.samples(ch, 0, u64::MAX);
                    assert_eq!(vals.len() as u64, t.first_at(5000), "step {step}, {trigger:?}, {block}");
                    for (i, v) in vals.iter().enumerate() {
                        assert!((*v as f64 - (origin + t.offset + i as f64 * step)).abs() < 0.01, "step {step} sample {i}: {v}");
                    }
                }
            }
        }
    }

    #[test]
    fn slower_analog_keeps_its_place_after_dropped_blocks() {
        // Blocks before the devices start together aren't kept; the values are again the times.
        for (step, dropped) in [(1.6, 1u64), (1.6, 3), (0.4, 2), (640.0, 3), (1.0, 2)] {
            let cap = Arc::new(Capture::new(1000, 8));
            cap.set_analog_channels(vec!["A0".into()], "V");
            cap.set_analog_timing(AnalogTiming { step, offset: 0.0 });
            let mut f = Feeder::new(cap.clone(), 1, 2000, &[], 0.0, 0);
            let mut sent = 0u64;
            for block in 0.. {
                let end = ((block + 1) as f64 * 333.0 / step).ceil() as u64;
                f.stage_analog(0, &(sent..end).map(|i| (i as f64 * step) as f32).collect::<Vec<_>>());
                sent = end;
                if block < dropped {
                    f.discard(333);
                } else if !f.push(&[0; 333]) {
                    break;
                }
            }
            let s = cap.snapshot();
            let t = s.analog.timing();
            assert_eq!(s.analog.channel_len(0), t.first_at(2000));
            for (i, v) in s.analog.samples(0, 0, u64::MAX).iter().enumerate() {
                let want = (dropped * 333) as f64 + t.offset + i as f64 * step;
                assert!((*v as f64 - want).abs() < 0.01, "step {step} sample {i}: {v}, expected {want}");
            }
        }
    }

    /// Feeds `volts` and a digital channel that is high from 1 V, both of the same signal.
    fn analog_run(volts: &dyn Fn(f64) -> f64, step: f64, block: usize, rising: bool, level: f64, pre: f64) -> Arc<Capture> {
        let total = 20_000usize;
        let ana: Vec<f32> = (0..(total as f64 / step) as usize).map(|i| volts(i as f64 * step) as f32).collect();
        let cap = Arc::new(Capture::new(1000, 8));
        cap.set_analog_channels(vec!["A0".into(), "A1".into()], "V");
        cap.set_analog_timing(AnalogTiming { step, offset: 0.0 });
        let mut f = Feeder::new(cap.clone(), 1, 4000, &[], pre, 0);
        f.trigger_on_analog(1, rising, level);
        let mut sent = 0;
        for start in (0..total).step_by(block) {
            let end = (start + block).min(total);
            let upto = ((end as f64 / step).ceil() as usize).min(ana.len());
            f.stage_analog(0, &vec![0.0; upto - sent]);
            f.stage_analog(1, &ana[sent..upto]);
            sent = upto;
            let dig: Vec<u8> = (start..end).map(|t| (volts(t as f64) >= 1.0) as u8).collect();
            if !f.push(&dig) {
                break;
            }
        }
        cap
    }

    #[test]
    fn analog_level_triggers_where_the_signal_crosses_it() {
        // High to start with, so a rising edge has to wait for the second period.
        let wave = |t: f64| 2.0 * (t / 1000.0 * std::f64::consts::TAU).cos();
        for step in [0.05, 1.0, 1.6, 8.0, 40.0] {
            for block in [37, 1000, 20_000] {
                for (rising, level, want) in [(true, 0.0, 750.0), (false, 0.0, 250.0), (true, 1.0, 833.3), (false, -1.0, 333.3)] {
                    let s = analog_run(&wave, step, block, rising, level, 0.05).snapshot();
                    assert_eq!((s.len, s.meta.trigger), (4000, Some(200)), "step {step}, block {block}");
                    // The digital copy of the signal rises at 833.3 in each period.
                    let rise = s.next_change(1, 0).into_iter().chain(s.next_change(1, s.next_change(1, 0).unwrap())).find(|&p| s.get(p) & 1 == 1).unwrap();
                    let trigger = (833.0 - (rise as f64 - 200.0)).rem_euclid(1000.0);
                    assert!((trigger - want).abs() <= step.max(1.0) + 1.0, "step {step}, block {block}, {rising} {level}: {trigger}");
                    let v = s.analog.value_at(1, 200).unwrap();
                    assert!((v as f64 - level).abs() < 0.013 * (step + 1.0), "{v} for {level}");
                }
            }
        }
    }

    #[test]
    fn analog_trigger_ignores_noise_and_starting_beyond_the_level() {
        let noisy = |t: f64| 1.5 + if t as u64 % 2 == 0 { 0.012 } else { -0.012 };
        assert_eq!(analog_run(&noisy, 1.0, 1000, true, 1.5, 0.1).snapshot().len, 0);
        assert_eq!(analog_run(&|_| 5.0, 1.0, 1000, true, 1.5, 0.1).snapshot().len, 0);
        let s = analog_run(&|t| if t < 9000.0 { noisy(t) } else if t < 9010.0 { 1.4 } else { 2.0 }, 1.0, 1000, true, 1.5, 0.1).snapshot();
        assert_eq!((s.meta.trigger, s.analog.value_at(1, 400), s.analog.value_at(1, 399)), (Some(400), Some(1.4), Some(1.4)));
    }


    #[test]
    fn mixed_signal_analog_stays_synced_on_triggered_and_fixed_captures() {
        // 1. Fixed-duration unarmed capture: chunk exceeds sample_limit.
        let cap = Arc::new(Capture::new(1000, 8));
        cap.set_analog_channels(vec!["A0".into()], "V");
        let mut f = Feeder::new(cap.clone(), 1, 50, &[], 0.1, 0);
        let dig: Vec<u8> = (0..120u8).collect();
        let ana: Vec<f32> = (0..120).map(|i| i as f32 * 0.1).collect();
        f.stage_analog(0, &ana);
        assert!(!f.push(&dig));
        let snap = cap.snapshot();
        assert_eq!(snap.len, 50);
        assert_eq!(snap.analog.channel_len(0), 50);
        assert!((snap.analog.value_at(0, 0).unwrap() - 0.0).abs() < 1e-6);
        assert!((snap.analog.value_at(0, 49).unwrap() - 4.9).abs() < 1e-6);

        // 2. Triggered capture with pre-trigger ring truncation:
        //    80 samples streamed in chunks of 30; rising edge on D0 at sample 65,
        //    limit = 20, pre = 0.25 (5 pre-trigger samples kept -> samples 60..80).
        let cap2 = Arc::new(Capture::new(1000, 8));
        cap2.set_analog_channels(vec!["A0".into()], "V");
        let terms = [TriggerTerm { channel: 0, condition: Condition::Rising }];
        let mut f2 = Feeder::new(cap2.clone(), 1, 20, &terms, 0.25, 0);
        let mut dig2 = vec![0u8; 80];
        dig2[65..].fill(1);
        let ana2: Vec<f32> = (0..80).map(|i| i as f32).collect();
        for chunk_start in (0..80).step_by(30) {
            let chunk_end = (chunk_start + 30).min(80);
            f2.stage_analog(0, &ana2[chunk_start..chunk_end]);
            let more = f2.push(&dig2[chunk_start..chunk_end]);
            if !more {
                break;
            }
        }
        let s2 = cap2.snapshot();
        assert_eq!(s2.len, 20);
        assert_eq!(s2.analog.channel_len(0), 20);
        assert_eq!(s2.meta.trigger, Some(5));
        // Sample 0 corresponds to original index 60; trigger sample 5 corresponds to index 65.
        assert!((s2.analog.value_at(0, 0).unwrap() - 60.0).abs() < 1e-6);
        assert!((s2.analog.value_at(0, 5).unwrap() - 65.0).abs() < 1e-6);
        assert!((s2.analog.value_at(0, 19).unwrap() - 79.0).abs() < 1e-6);
        assert_eq!(s2.get(4) & 1, 0);
        assert_eq!(s2.get(5) & 1, 1);
    }

    #[test]
    fn another_devices_trigger_cuts_in_the_ring_the_block_or_later() {
        let ramp = |n: std::ops::Range<u64>| n.map(|v| (v % 251) as u8).collect::<Vec<u8>>();
        // (trigger index, limit, first kept sample)
        for (at, limit, first) in [(1_000u64, 400u64, 900u64), (2_050, 400, 1_950), (1_000, 3_000, 250), (20, 400, 100), (1_000, 40, 990)] {
            let cap = Arc::new(Capture::new(1000, 8));
            cap.set_analog_channels(vec!["A0".into()], "V");
            let mut f = Feeder::new(cap.clone(), 1, limit, &[], 0.25, 0);
            f.follow_others(1_800);
            assert!(f.armed());
            let mut feed = |r: std::ops::Range<u64>, fire: bool| {
                f.stage_analog(0, &r.clone().map(|v| v as f32).collect::<Vec<_>>());
                if fire { f.fire(&ramp(r), at, false) } else if f.armed() { f.hold(&ramp(r)) } else { f.push(&ramp(r)) }
            };
            assert!(feed(0..1_000, false) && feed(1_000..2_000, false));
            let mut more = feed(2_000..2_100, true);
            let mut next = 2_100;
            while more {
                more = feed(next..next + 100, false);
                next += 100;
            }
            let s = cap.snapshot();
            assert_eq!((s.len, s.meta.trigger), (limit, None));
            assert_eq!(s.samples(0, 5), ramp(first..first + 5).iter().map(|&v| v as u64).collect::<Vec<_>>(), "trigger at {at}");
            assert_eq!(s.get(limit - 1), ramp(first + limit - 1..first + limit)[0] as u64);
            assert_eq!((s.analog.channel_len(0), s.analog.value_at(0, 0), s.analog.value_at(0, limit - 1)), (limit, Some(first as f32), Some((first + limit - 1) as f32)));
        }
    }

    #[test]
    fn rising_trigger_keeps_pretrigger() {
        let cap = Arc::new(Capture::new(1000, 8));
        let terms = [TriggerTerm { channel: 2, condition: Condition::Rising }];
        let mut f = Feeder::new(cap.clone(), 1, 100, &terms, 0.1, 0);
        let mut data = vec![0u8; 500];
        for (i, x) in data.iter_mut().enumerate().skip(300) {
            *x = 4 | (i as u8 & 1);
        }
        assert!(f.push(&data[..250]));
        assert!(!f.push(&data[250..]));
        let s = cap.snapshot();
        assert_eq!(s.len, 100);
        assert_eq!(s.meta.trigger, Some(10));
        assert_eq!(s.get(9), 0);
        assert_eq!(s.get(10) & 4, 4);
    }

    #[test]
    fn pulse_less_triggers_on_glitch() {
        let cap = Arc::new(Capture::new(1_000_000, 8));
        // Trigger on high pulse < 5 us (< 5 samples).
        let pt = PulseTrigger { channel: 0, high: true, mode: PulseMode::Less, duration_s: 5e-6 };
        let mut f = Feeder::with_pulse(cap.clone(), 1, 100, &[], Some(&pt), 0.1, 0);
        let mut data = vec![0u8; 300];
        // Normal 10-sample pulse at 20..30 (should NOT trigger).
        data[20..30].fill(1);
        // 2-sample glitch at 100..102 (SHOULD trigger at sample 102).
        data[100..102].fill(1);
        assert!(!f.push(&data));
        let s = cap.snapshot();
        assert_eq!(s.meta.trigger, Some(10));
        // 2 samples before trigger should be high (100, 101 -> indices 8, 9), trigger index 10 is low.
        assert_eq!(s.get(7), 0);
        assert_eq!(s.get(8), 1);
        assert_eq!(s.get(9), 1);
        assert_eq!(s.get(10), 0);
    }

    #[test]
    fn pulse_greater_triggers_on_timeout() {
        let cap = Arc::new(Capture::new(1_000_000, 8));
        // Trigger when low for >= 20 us (20 samples).
        let pt = PulseTrigger { channel: 0, high: false, mode: PulseMode::Greater, duration_s: 20e-6 };
        let mut f = Feeder::with_pulse(cap.clone(), 1, 100, &[], Some(&pt), 0.2, 0);
        let mut data = vec![1u8; 300];
        // Short 5-sample low pulse at 10..15.
        data[10..15].fill(0);
        // Long 40-sample low pulse at 50..90 -> fires at sample 69 (20th low sample).
        data[50..90].fill(0);
        assert!(!f.push(&data));
        let s = cap.snapshot();
        assert_eq!(s.meta.trigger, Some(20));
        assert_eq!(s.get(20), 0);
    }

    #[test]
    fn pretrigger_time_to_samples() {
        assert_eq!(pretrigger_samples(0.1, 1_000_000, 1), (100_000, false));
        assert_eq!(pretrigger_samples(0.1, 24_000_000, 1), (2_400_000, false));
        assert_eq!(pretrigger_samples(1.0, 24_000_000, 2), (24_000_000, false));
        assert_eq!(pretrigger_samples(0.0, 24_000_000, 1), (0, false));
        assert_eq!(pretrigger_samples(5.0, 1_000_000, 1), (1_000_000, false));
        // 1 s at 100 MHz with 16 channels wants 200 MB.
        assert_eq!(pretrigger_samples(1.0, 100_000_000, 2), (PRETRIGGER_CAP_BYTES / 2, true));
        assert_eq!(pretrigger_samples(0.5, 200_000_000, 1), (PRETRIGGER_CAP_BYTES, true));
    }

    #[test]
    fn until_stopped_keeps_pretrigger_time() {
        let cap = Arc::new(Capture::new(10_000, 8));
        let terms = [TriggerTerm { channel: 0, condition: Condition::Rising }];
        let (pre, _) = pretrigger_samples(0.1, 10_000, 1);
        let mut f = Feeder::new(cap.clone(), 1, 0, &terms, 0.1, pre);
        // 500 ms low, then high.
        let mut data = vec![0u8; 6000];
        data[5000..].fill(1);
        for chunk in data.chunks(700) {
            assert!(f.push(chunk));
        }
        let s = cap.snapshot();
        assert_eq!(f.trigger_at(), Some(1000));
        assert_eq!(s.meta.trigger, Some(1000));
        assert_eq!(s.len, 2000);
        assert_eq!(s.get(999), 0);
        assert_eq!(s.get(1000), 1);
    }

    #[test]
    fn triggers_work_for_24_32_and_64_channel_captures() {
        // 24-channel (unitsize = 4): rising on D23 while D20 is high.
        let cap24 = Arc::new(Capture::new(1_000_000, 24));
        let terms24 = [
            TriggerTerm { channel: 23, condition: Condition::Rising },
            TriggerTerm { channel: 20, condition: Condition::High },
        ];
        let mut f24 = Feeder::new(cap24.clone(), 4, 80, &terms24, 0.25, 0);
        let mut raw24 = Vec::with_capacity(400 * 4);
        for i in 0..400usize {
            let mut w = 0u32;
            if i == 50 {
                w |= 1 << 23; // D20 low -> must NOT trigger
            }
            if i >= 200 {
                w |= 1 << 20;
            }
            if i >= 250 {
                w |= 1 << 23; // D23 rises while D20 high -> fires!
            }
            raw24.extend_from_slice(&w.to_le_bytes());
        }
        assert!(!f24.push(&raw24));
        let s24 = cap24.snapshot();
        assert_eq!(s24.meta.unitsize, 4);
        assert_eq!(s24.len, 80);
        assert_eq!(s24.meta.trigger, Some(20));
        assert_eq!(s24.get(19) & (1u64 << 23), 0);
        assert_ne!(s24.get(20) & (1u64 << 23), 0);
        assert_ne!(s24.get(20) & (1u64 << 20), 0);

        // 32-channel (unitsize = 4): pulse-width glitch trigger on D31.
        let cap32 = Arc::new(Capture::new(1_000_000, 32));
        let pt32 = PulseTrigger { channel: 31, high: true, mode: PulseMode::Less, duration_s: 5e-6 };
        let mut f32 = Feeder::with_pulse(cap32.clone(), 4, 100, &[], Some(&pt32), 0.1, 0);
        let mut raw32 = Vec::with_capacity(300 * 4);
        for i in 0..300usize {
            let w = if (20..32).contains(&i) || (120..123).contains(&i) { 1u32 << 31 } else { 0 };
            raw32.extend_from_slice(&w.to_le_bytes());
        }
        assert!(!f32.push(&raw32));
        let s32 = cap32.snapshot();
        assert_eq!(s32.meta.trigger, Some(10));
        assert_ne!(s32.get(9) & (1u64 << 31), 0);
        assert_eq!(s32.get(10) & (1u64 << 31), 0);

        // 64-channel (unitsize = 8): rising on D63 + high on D32 + low on D0.
        let cap64 = Arc::new(Capture::new(1_000_000, 64));
        let terms64 = [
            TriggerTerm { channel: 63, condition: Condition::Rising },
            TriggerTerm { channel: 32, condition: Condition::High },
            TriggerTerm { channel: 0, condition: Condition::Low },
        ];
        let mut f64 = Feeder::new(cap64.clone(), 8, 100, &terms64, 0.2, 0);
        let mut raw64 = Vec::with_capacity(300 * 8);
        for i in 0..300usize {
            let mut w = 0u64;
            if i >= 100 {
                w |= 1u64 << 32;
            }
            if i == 120 {
                w |= (1u64 << 63) | 1u64; // D0 is high -> must NOT trigger
            }
            if i >= 180 {
                w |= 1u64 << 63; // D63 rises while D32=1, D0=0 -> fires!
            }
            raw64.extend_from_slice(&w.to_le_bytes());
        }
        assert!(!f64.push(&raw64));
        let s64 = cap64.snapshot();
        assert_eq!(s64.meta.unitsize, 8);
        assert_eq!(s64.len, 100);
        assert_eq!(s64.meta.trigger, Some(20));
        assert_eq!(s64.get(19) & (1u64 << 63), 0);
        assert_ne!(s64.get(20) & (1u64 << 63), 0);
        assert_ne!(s64.get(20) & (1u64 << 32), 0);
        assert_eq!(s64.get(20) & 1, 0);

        // Pre-trigger cap scales cleanly with unitsize 4 and 8.
        assert_eq!(pretrigger_samples(1.0, 100_000_000, 4), (PRETRIGGER_CAP_BYTES / 4, true));
        assert_eq!(pretrigger_samples(1.0, 100_000_000, 8), (PRETRIGGER_CAP_BYTES / 8, true));
    }

    use crate::capture::CHUNK;

    /// Samples with noise on the low bits and `bit` rising at `hit`.
    fn stream(len: usize, hit: usize, bit: u8) -> Vec<u64> {
        let mut seed = 11u64;
        (0..len)
            .map(|i| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (seed >> 60) | if i >= hit { 1u64 << bit } else { 0 }
            })
            .collect()
    }

    fn bytes(samples: &[u64], unit: usize) -> Vec<u8> {
        samples.iter().flat_map(|v| v.to_le_bytes()[..unit].to_vec()).collect()
    }

    /// Feed `samples` in `block`-sample pushes through a rising trigger on `bit`
    /// and check the capture against the plain definition: the `pre` samples
    /// before the hit (or all of them, if fewer), then everything after, up to
    /// the limit. Also checks the ring stays under `pre` plus one chunk.
    fn check(samples: &[u64], hit: usize, bit: u8, channels: usize, block: usize, limit: u64, pre: f64, pre_unlimited: u64) {
        let unit = if channels > 8 { 2 } else { 1 };
        let cap = Arc::new(Capture::new(1_000_000, channels));
        let terms = [TriggerTerm { channel: bit, condition: Condition::Rising }];
        let mut f = Feeder::new(cap.clone(), unit, limit, &terms, pre, pre_unlimited);
        let pre_samples = f.pre_samples;
        let data = bytes(samples, unit);
        let mut fed = 0;
        let mut more = true;
        for part in data.chunks(block * unit) {
            if !more {
                break;
            }
            more = f.push(part);
            fed += part.len() / unit;
            if f.armed() {
                assert!(f.ring_samples() < pre_samples + CHUNK, "ring holds {} after {fed}", f.ring_samples());
                assert!(f.ring_samples() >= pre_samples.min(fed));
            }
        }
        let start = hit.saturating_sub(pre_samples);
        let end = if limit == 0 { samples.len() } else { (start + limit as usize).min(samples.len()) };
        let s = cap.snapshot();
        assert_eq!(f.trigger_at(), Some((hit - start) as u64));
        assert_eq!(s.meta.trigger, Some((hit - start) as u64));
        assert_eq!(s.len as usize, end - start);
        assert!(s.samples(0, s.len) == samples[start..end], "samples differ");
        if limit > 0 && end - start == limit as usize {
            assert!(!more, "capture should be complete");
        }
    }

    #[test]
    fn pretrigger_over_a_chunk_mid_chunk_hit() {
        let hit = 3 * CHUNK + 12_345;
        check(&stream(hit + 500_000, hit, 5), hit, 5, 8, 480_000, 0, 0.0, 2 * CHUNK as u64 + 1000);
    }

    #[test]
    fn hit_before_ring_fills() {
        let hit = 3000;
        check(&stream(10_000, hit, 5), hit, 5, 8, 700, 0, 0.0, 5000);
        check(&stream(2 * CHUNK, CHUNK + 5, 5), CHUNK + 5, 5, 8, 100_000, 0, 0.0, 3 * CHUNK as u64);
    }

    #[test]
    fn hit_in_first_block() {
        check(&stream(10_000, 3000, 5), 3000, 5, 8, 4096, 0, 0.0, 5000);
        check(&stream(10_000, 3000, 5), 3000, 5, 8, 4096, 0, 0.0, 1000);
        check(&stream(10_000, 3000, 5), 3000, 5, 8, 4096, 0, 0.0, 0);
    }

    #[test]
    fn sixteen_channels() {
        let hit = CHUNK + CHUNK / 2 + 77;
        check(&stream(hit + 200_000, hit, 12), hit, 12, 16, 240_000, 0, 0.0, CHUNK as u64 + 999);
    }

    #[test]
    fn sample_limit_exactly_filled() {
        // Kept pre-trigger samples plus the rest end exactly at the last sample fed.
        let (limit, hit) = (10_000usize, 6000);
        check(&stream(hit - 3000 + limit, hit, 5), hit, 5, 8, 1000, limit as u64, 0.3, 0);
        let (limit, hit) = (3 * CHUNK, 4 * CHUNK + 100);
        check(&stream(hit - (limit as f64 * 0.5) as usize + limit, hit, 5), hit, 5, 8, 480_000, limit as u64, 0.5, 0);
        // More data than the limit: the rest is cut off.
        check(&stream(hit + 2 * CHUNK, hit, 5), hit, 5, 8, 480_000, limit as u64, 0.5, 0);
    }
}
