//! Runs one device's acquisition: feeds its samples into a capture and, when several devices
//! record together, keeps them in step.

use crate::capture::{unitsize_for_channels, Capture};
use crate::devices::{AnalogTrigger, Driver};
use crate::engine::{AcqState, Status};
use crate::trigger::{pretrigger_samples, Feeder, PulseTrigger, TriggerTerm, PRETRIGGER_CAP_BYTES};
use parking_lot::{Condvar, Mutex};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the first device to deliver samples waits for the others.
const SILENT_AFTER: Duration = Duration::from_secs(10);
const OUT_OF_MEMORY: &str = "Stopped because the computer was running out of memory. Everything recorded up to then was kept.";

const NO_TRIGGER_LEFT: &str = "The capture ended because no device was left that could trigger";
/// How far one device's samples may be ahead of another's when that one triggers.
const SLACK_S: f64 = 0.25;
const SLACK_BYTES: u64 = PRETRIGGER_CAP_BYTES / 4;

#[derive(Clone, Copy, PartialEq)]
enum Shot {
    /// No device has a trigger condition.
    Unused,
    Waiting,
    /// Moment on the computer's clock.
    Fired(f64),
    /// Every device with a condition ended without meeting it.
    Lost,
}

struct Gate {
    open: bool,
    /// Streaming devices that have not delivered samples yet.
    waiting: Vec<bool>,
    silent: Vec<bool>,
    first: Option<Instant>,
    /// Devices whose trigger conditions may still be met.
    hunting: Vec<bool>,
    shot: Shot,
    /// Streaming devices without a kept sample yet, and when the last of the others began.
    uncovered: Vec<bool>,
    covered_from: f64,
}

/// Devices recording together. Nothing is kept until every streaming device delivers samples,
/// so that one uploading its firmware doesn't leave the others with a long head start.
pub(crate) struct Group {
    epoch: Instant,
    gate: Mutex<Gate>,
    opened: Condvar,
    stops: Vec<Arc<AtomicBool>>,
    out_of_memory: AtomicBool,
    /// Whether to say that no trigger was possible any more; not after a stop by the user.
    tell_lost: AtomicBool,
}

impl Group {
    /// `streaming[i]` is false for a device that fills its own memory first and sends it afterwards.
    /// `hunting[i]` is true for a device with trigger conditions; the first one met starts all devices.
    pub fn new(streaming: Vec<bool>, hunting: Vec<bool>, stops: Vec<Arc<AtomicBool>>) -> Group {
        Group {
            epoch: Instant::now(),
            gate: Mutex::new(Gate {
                open: !streaming.contains(&true),
                silent: vec![false; streaming.len()],
                uncovered: streaming.clone(),
                covered_from: f64::NEG_INFINITY,
                waiting: streaming,
                first: None,
                shot: if hunting.contains(&true) { Shot::Waiting } else { Shot::Unused },
                hunting,
            }),
            opened: Condvar::new(),
            stops,
            out_of_memory: AtomicBool::new(false),
            tell_lost: AtomicBool::new(false),
        }
    }

    fn shot(&self) -> Shot {
        self.gate.lock().shot
    }

    /// Reports a trigger; returns the moment that counts, and whether it is this one. None if
    /// some device wasn't recording yet, so that every device holds the trigger.
    fn fire(&self, moment: f64) -> Option<(f64, bool)> {
        let mut gate = self.gate.lock();
        if let Shot::Fired(t) = gate.shot {
            return Some((t, false));
        }
        if gate.uncovered.contains(&true) || moment < gate.covered_from {
            return None;
        }
        gate.shot = Shot::Fired(moment);
        self.opened.notify_all();
        Some((moment, true))
    }

    /// Device `i` keeps samples from this moment on.
    fn covers(&self, i: usize, from: f64) {
        let mut gate = self.gate.lock();
        gate.uncovered[i] = false;
        gate.covered_from = gate.covered_from.max(from);
    }

    /// For a device that fills its own memory: waits for another one's trigger. False if there won't be one.
    fn wait_fired(&self, stop: &AtomicBool) -> bool {
        let mut gate = self.gate.lock();
        while gate.shot == Shot::Waiting && !stop.load(Ordering::Relaxed) {
            self.opened.wait_for(&mut gate, Duration::from_millis(50));
        }
        matches!(gate.shot, Shot::Fired(_))
    }

    fn open_when_complete(&self, gate: &mut Gate) {
        if !gate.waiting.contains(&true) {
            gate.open = true;
            self.opened.notify_all();
        }
    }

    #[cfg(test)]
    pub fn pretend_waiting(&self) {
        self.gate.lock().first = Instant::now().checked_sub(SILENT_AFTER * 2);
    }

    /// Device `i` delivered samples; true once they are to be kept.
    pub fn admit(&self, i: usize) -> bool {
        let mut gate = self.gate.lock();
        if gate.open {
            return !gate.silent[i];
        }
        gate.waiting[i] = false;
        let first = *gate.first.get_or_insert_with(Instant::now);
        if first.elapsed() > SILENT_AFTER {
            for j in 0..self.stops.len() {
                if std::mem::take(&mut gate.waiting[j]) {
                    gate.silent[j] = true;
                    self.stops[j].store(true, Ordering::Relaxed);
                }
            }
        }
        // The block that completes the set began before the others were ready.
        self.open_when_complete(&mut gate);
        false
    }

    /// Device `i` ended; the others no longer wait for it.
    fn leave(&self, i: usize) {
        let mut gate = self.gate.lock();
        gate.waiting[i] = false;
        self.open_when_complete(&mut gate);
        gate.uncovered[i] = false;
        gate.hunting[i] = false;
        if gate.shot == Shot::Waiting && !gate.hunting.contains(&true) {
            gate.shot = Shot::Lost;
            self.tell_lost.store(!self.stops[i].load(Ordering::Relaxed) || gate.silent[i], Ordering::Relaxed);
            self.stops.iter().for_each(|s| s.store(true, Ordering::Relaxed));
            self.opened.notify_all();
        }
    }

    fn wait_open(&self, stop: &AtomicBool) {
        let mut gate = self.gate.lock();
        while !gate.open && !stop.load(Ordering::Relaxed) {
            self.opened.wait_for(&mut gate, Duration::from_millis(50));
        }
    }

    fn seconds(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64()
    }
}

/// Relates a device's samples to the computer's clock. Blocks arrive late, never early, so the
/// earliest estimate is the closest; only recent ones count, as the two clocks drift apart.
struct Clock {
    period: f64,
    seen: u64,
    since: f64,
    earlier: f64,
    recent: f64,
}

const CLOCK_WINDOW_S: f64 = 2.0;

impl Clock {
    fn new(period: f64, began: f64) -> Clock {
        Clock { period, seen: 0, since: f64::NAN, earlier: f64::INFINITY, recent: began }
    }

    /// `n` more samples had arrived at `now`.
    fn block(&mut self, now: f64, n: u64) {
        self.seen += n;
        let began = now - self.seen as f64 * self.period;
        if self.since.is_nan() {
            self.since = now;
        } else if now - self.since > CLOCK_WINDOW_S {
            self.earlier = self.recent;
            self.recent = began;
            self.since = now;
        }
        self.recent = self.recent.min(began);
    }

    fn moment(&self, index: u64) -> f64 {
        self.earlier.min(self.recent) + index as f64 * self.period
    }

    fn index(&self, moment: f64) -> u64 {
        ((moment - self.moment(0)) / self.period).round().max(0.0) as u64
    }
}

pub(crate) struct Member {
    pub group: Arc<Group>,
    pub index: usize,
    /// Moment of the first kept sample, in seconds on the computer's clock.
    pub began: Arc<Mutex<Option<f64>>>,
    pub streaming: bool,
    /// Clock error against the other devices, as far as known.
    pub ppm: f64,
}

pub(crate) struct Recording {
    pub driver: Box<dyn Driver>,
    pub capture: Arc<Capture>,
    pub channels: usize,
    pub samplerate: u64,
    pub sample_limit: u64,
    pub trigger: Vec<TriggerTerm>,
    pub pulse_trigger: Option<PulseTrigger>,
    /// With the position of its channel among the recorded ones.
    pub analog_trigger: Option<(usize, AnalogTrigger)>,
    pub pretrigger: f64,
    pub pretrigger_time: f64,
    pub status: Arc<Mutex<Status>>,
    pub stop: Arc<AtomicBool>,
    pub member: Option<Member>,
}

impl Recording {
    /// Blocks until the capture is complete, stopped or failed.
    pub fn run(mut self) {
        let unit = unitsize_for_channels(self.channels);
        let rate = self.samplerate;
        let analog = self.capture.analog_snapshot();
        // Memory per digital sample, with the analog samples spread over them.
        let bytes = unit + (4.0 * analog.channel_count() as f64 / analog.timing().step).ceil() as usize;
        let (mut pre_samples, mut capped) = pretrigger_samples(self.pretrigger_time, rate, bytes);
        let member = self.member.as_ref();
        let hunts = !self.trigger.is_empty() || self.pulse_trigger.is_some() || self.analog_trigger.is_some();
        // A device that fills its own memory begins with another one's trigger, unless it has conditions itself.
        let starts_late = member.is_some_and(|m| !m.streaming && !hunts && m.group.shot() != Shot::Unused);
        let follows = member.is_some_and(|m| m.group.shot() != Shot::Unused) && !starts_late;
        let slack = ((rate as f64 * SLACK_S) as u64).min(SLACK_BYTES / bytes as u64);
        if follows {
            let room = PRETRIGGER_CAP_BYTES / bytes as u64 - slack;
            capped |= pre_samples > room;
            pre_samples = pre_samples.min(room);
        }
        let capped = capped && self.sample_limit == 0;
        let feeder = RefCell::new(Feeder::with_pulse(
            self.capture.clone(),
            unit,
            self.sample_limit,
            &self.trigger,
            self.pulse_trigger.as_ref(),
            self.pretrigger,
            pre_samples,
        ));
        if let Some((channel, t)) = self.analog_trigger {
            feeder.borrow_mut().trigger_on_analog(channel, t.rising, t.level);
        }
        if follows {
            feeder.borrow_mut().follow_others(slack as usize);
        }
        let status = &self.status;
        let stop = &self.stop;
        let mut clock = Clock::new((1.0 + member.map_or(0.0, |m| m.ppm) / 1e6) / rate as f64, f64::INFINITY);
        if let Some(m) = member.filter(|m| !m.streaming) {
            m.group.wait_open(stop);
            if starts_late {
                status.lock().state = AcqState::Waiting;
                if !m.group.wait_fired(stop) {
                    m.group.leave(m.index);
                    status.lock().state = AcqState::Done;
                    return;
                }
            }
            clock.recent = m.group.seconds();
            *m.began.lock() = Some(clock.recent);
        }
        // Until when the moment of the first kept sample is still improved.
        let mut settle: Option<f64> = None;
        let mut announced = false;
        #[cfg(feature = "hardware")]
        let mut memory = crate::memory::MemoryGuard::new();
        let mut out_of_memory = false;
        let mut analog_sink = |ch: usize, samples: &[f32]| {
            feeder.borrow_mut().stage_analog(ch, samples);
        };
        let mut sink = |d: &[u8]| {
            let mut f = feeder.borrow_mut();
            if let Some(m) = member.filter(|m| m.streaming) {
                if !m.group.admit(m.index) {
                    f.discard((d.len() / unit) as u64);
                    return !stop.load(Ordering::Relaxed);
                }
                clock.block(m.group.seconds(), (d.len() / unit) as u64);
                if f.seen() == 0 {
                    m.group.covers(m.index, clock.moment(0));
                }
            }
            if !announced {
                status.lock().state = if f.armed() { AcqState::Waiting } else { AcqState::Running };
                announced = true;
            }
            let was_armed = f.armed();
            let more = match member.filter(|_| was_armed) {
                None => f.push(d),
                Some(m) => {
                    let seen = f.seen();
                    let at = match m.group.shot() {
                        Shot::Fired(t) => Some((clock.index(t), false)),
                        Shot::Lost => return false,
                        _ => {
                            let mut from = 0;
                            loop {
                                let Some(i) = f.find(d, from) else { break None };
                                let at = seen + i as u64;
                                match m.group.fire(clock.moment(at)) {
                                    Some((_, true)) => break Some((at, true)),
                                    Some((t, false)) => break Some((clock.index(t), false)),
                                    None => from = i + 1,
                                }
                            }
                        }
                    };
                    match at {
                        Some((at, own)) if at < seen + (d.len() / unit) as u64 => f.fire(d, at, own),
                        _ => f.hold(d),
                    }
                }
            };
            if let Some(m) = member.filter(|_| !f.armed()) {
                let now = m.group.seconds();
                if now <= *settle.get_or_insert(now + CLOCK_WINDOW_S) {
                    *m.began.lock() = Some(clock.moment(f.start()));
                }
            }
            if was_armed && !f.armed() {
                let mut st = status.lock();
                st.state = AcqState::Running;
                // Only a full ring was cut by the cap; a shorter one holds all there was.
                if capped && f.trigger_at() == Some(pre_samples) {
                    st.pretrigger_kept = Some(pre_samples as f64 / rate as f64);
                }
            }
            #[cfg(feature = "hardware")]
            {
                out_of_memory = more && memory.is_low();
                if let Some(m) = member {
                    // Low memory ends the capture on every device.
                    if out_of_memory {
                        m.group.out_of_memory.store(true, Ordering::Relaxed);
                    }
                    out_of_memory |= more && m.group.out_of_memory.load(Ordering::Relaxed);
                }
            }
            more && !out_of_memory
        };
        let progress = |m: &str| status.lock().message = m.to_string();
        let mut res = self.driver.acquire_mixed(rate, &mut sink, &mut analog_sink, stop, &progress);
        // The link's real speed can have left room for fewer.
        self.capture.set_recorded(self.driver.recorded());
        if let Some(m) = member {
            m.group.leave(m.index);
            if m.group.gate.lock().silent[m.index] {
                res = Err(format!("Sent nothing for {} s, so the capture went on without it", SILENT_AFTER.as_secs()));
            }
        }
        let mut st = status.lock();
        if out_of_memory {
            st.notice = Some(OUT_OF_MEMORY.into());
        } else if hunts && member.is_some_and(|m| m.group.shot() == Shot::Lost && m.group.tell_lost.load(Ordering::Relaxed)) {
            st.notice = Some(NO_TRIGGER_LEFT.into());
        }
        match res {
            Ok(()) => {
                st.state = AcqState::Done;
                st.message.clear();
            }
            Err(e) => {
                st.state = AcqState::Error;
                st.message = e;
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::trigger::Condition;

    const RATE: u64 = 1_000_000;

    /// Sends the time in microseconds as sample values, so that every sample tells when it was taken.
    struct Ticker {
        group: Arc<Group>,
        starts_after: f64,
        /// Samples per block, and how long a block is under way.
        block: u64,
        latency: Duration,
        memory: Option<u64>,
        ends_after: Option<u64>,
        rate: u64,
    }

    impl Driver for Ticker {
        fn channels(&self) -> usize {
            64
        }
        fn acquire(&mut self, _: u64, sink: &mut dyn FnMut(&[u8]) -> bool, stop: &AtomicBool, _: &dyn Fn(&str)) -> Result<(), String> {
            std::thread::sleep(Duration::from_secs_f64(self.starts_after));
            let t0 = self.group.seconds();
            let block = self.memory.unwrap_or(self.block);
            let mut sent = 0;
            while !stop.load(Ordering::Relaxed) {
                let data: Vec<u8> = (sent..sent + block).flat_map(|n| (((t0 + n as f64 / self.rate as f64) * 1e6) as u64).to_le_bytes()).collect();
                sent += block;
                let due = t0 + sent as f64 / self.rate as f64 + self.latency.as_secs_f64();
                std::thread::sleep(Duration::from_secs_f64((due - self.group.seconds()).max(0.0)));
                if !sink(&data) || self.memory.is_some() || self.ends_after.is_some_and(|n| sent >= n) {
                    break;
                }
            }
            Ok(())
        }
    }

    struct Setup {
        starts_after: f64,
        block: u64,
        latency_ms: u64,
        memory: Option<u64>,
        ends_after: Option<u64>,
        /// Rising edge of this bit of the time.
        trigger: Option<u8>,
        rate: u64,
    }

    const PLAIN: Setup = Setup { starts_after: 0.0, block: 2_000, latency_ms: 1, memory: None, ends_after: None, trigger: None, rate: RATE };

    fn run(setups: &[Setup], limit_s: f64, pre: f64) -> Vec<(Arc<Capture>, Status, Option<f64>)> {
        let stops: Vec<Arc<AtomicBool>> = setups.iter().map(|_| Arc::default()).collect();
        let group = Arc::new(Group::new(
            setups.iter().map(|s| s.memory.is_none()).collect(),
            setups.iter().map(|s| s.trigger.is_some()).collect(),
            stops.clone(),
        ));
        let threads: Vec<_> = setups
            .iter()
            .zip(stops)
            .enumerate()
            .map(|(index, (s, stop))| {
                let (capture, status, began) = (Arc::new(Capture::new(s.rate, 64)), Arc::<Mutex<Status>>::default(), Arc::<Mutex<Option<f64>>>::default());
                let r = Recording {
                    driver: Box::new(Ticker {
                        group: group.clone(),
                        starts_after: s.starts_after,
                        block: s.block,
                        latency: Duration::from_millis(s.latency_ms),
                        memory: s.memory,
                        ends_after: s.ends_after,
                        rate: s.rate,
                    }),
                    capture: capture.clone(),
                    channels: 64,
                    samplerate: s.rate,
                    sample_limit: (limit_s * s.rate as f64) as u64,
                    trigger: s.trigger.iter().map(|&channel| TriggerTerm { channel, condition: Condition::Rising }).collect(),
                    pulse_trigger: None,
                    analog_trigger: None,
                    pretrigger: pre,
                    pretrigger_time: 0.0,
                    status: status.clone(),
                    stop,
                    member: Some(Member { group: group.clone(), index, began: began.clone(), streaming: s.memory.is_none(), ppm: 0.0 }),
                };
                let t = std::thread::spawn(move || r.run());
                (t, capture, status, began)
            })
            .collect();
        threads
            .into_iter()
            .map(|(t, c, s, b)| {
                t.join().unwrap();
                let (s, b) = (s.lock().clone(), *b.lock());
                (c, s, b)
            })
            .collect()
    }

    /// Most a loaded computer may delay blocks, in microseconds.
    const LATE: f64 = 25_000.0;

    #[test]
    fn one_trigger_cuts_every_device_at_the_same_moment() {
        // The one that triggers is in turn behind the other and ahead of it.
        for (a, b) in [(1, 40), (40, 1)] {
            let out = run(
                &[
                    Setup { latency_ms: a, trigger: Some(17), ..PLAIN },
                    Setup { latency_ms: b, starts_after: 0.01, block: 700, rate: RATE / 4, ..PLAIN },
                ],
                0.1,
                0.5,
            );
            let first: Vec<f64> = out.iter().map(|(c, ..)| c.snapshot().get(0) as f64).collect();
            let (s0, s1) = (out[0].0.snapshot(), out[1].0.snapshot());
            assert_eq!((s0.len, s1.len), (100_000, 25_000));
            // The trigger is at 2^17 us; half of the capture lies before it.
            assert_eq!((s0.meta.trigger, s1.meta.trigger), (Some(50_000), None));
            assert_eq!(s0.get(50_000) >> 17, 1);
            assert!((first[0] - (131_072.0 - 50_000.0)).abs() < 5.0);
            // The latency can't be known, so that is how far they are apart.
            assert!((first[1] - first[0]).abs() < 39_000.0 + LATE, "{first:?}");
            for (i, (_, st, began)) in out.iter().enumerate() {
                assert_eq!(st.state, AcqState::Done);
                let late = began.unwrap() * 1e6 - first[i];
                let latency = [a, b][i] as f64 * 1e3;
                assert!((latency - 500.0..latency + LATE).contains(&late), "device {i} placed {late} us late");
            }
        }
    }

    #[test]
    fn the_first_condition_met_counts() {
        // Bit 16 rises at 65 ms on the second device, bit 17 at 131 ms on the first.
        let out = run(&[Setup { trigger: Some(17), ..PLAIN }, Setup { trigger: Some(16), ..PLAIN }], 0.02, 0.1);
        let (s0, s1) = (out[0].0.snapshot(), out[1].0.snapshot());
        assert_eq!((s0.meta.trigger, s1.meta.trigger), (None, Some(2_000)));
        assert_eq!((s0.len, s1.len), (20_000, 20_000));
        assert!((s0.get(0) as f64 - s1.get(0) as f64).abs() < LATE);
    }

    #[test]
    fn a_trigger_counts_once_every_device_records() {
        // Bit 10 rises every 2 ms, long before the second device's first block of 50 ms is complete.
        let out = run(&[Setup { trigger: Some(10), block: 1_000, ..PLAIN }, Setup { block: 50_000, ..PLAIN }], 0.2, 0.0);
        let (s0, s1) = (out[0].0.snapshot(), out[1].0.snapshot());
        assert_eq!((s0.len, s1.len), (200_000, 200_000));
        assert!(s1.get(0) as f64 <= s0.get(s0.meta.trigger.unwrap()) as f64 + LATE);
        assert!(s1.get(0) > 50_000, "{}", s1.get(0));
    }

    #[test]
    fn a_device_with_a_memory_starts_with_the_others_trigger() {
        let out = run(&[Setup { trigger: Some(16), ..PLAIN }, Setup { memory: Some(10_000), ..PLAIN }], 0.05, 0.1);
        let s = out[1].0.snapshot();
        assert_eq!(s.len, 10_000);
        assert!((65_536.0..65_536.0 + 2.0 * LATE).contains(&(s.get(0) as f64)), "{}", s.get(0));
        // With a condition of its own it starts at once and its trigger starts the others.
        let out = run(&[PLAIN, Setup { memory: Some(100_000), trigger: Some(16), ..PLAIN }], 0.02, 0.1);
        let (s0, s1) = (out[0].0.snapshot(), out[1].0.snapshot());
        assert_eq!((s0.len, s1.len, s1.meta.trigger), (20_000, 20_000, Some(2_000)));
        assert!((s0.get(0) as f64 - s1.get(0) as f64).abs() < LATE);
    }

    #[test]
    fn everyone_ends_when_no_trigger_is_possible() {
        let out = run(&[Setup { trigger: Some(40), ends_after: Some(30_000), ..PLAIN }, PLAIN, Setup { memory: Some(1000), ..PLAIN }], 0.0, 0.1);
        assert!(out.iter().all(|(c, st, _)| c.len() == 0 && st.state == AcqState::Done));
        assert_eq!(out.iter().filter(|o| o.1.notice.as_deref() == Some(NO_TRIGGER_LEFT)).count(), 1);
    }

    #[test]
    fn the_clock_follows_drift_and_ignores_late_blocks() {
        // A device 100 ppm fast for an hour, with blocks up to 30 ms late.
        let mut c = Clock::new(1e-6, f64::INFINITY);
        let actual = 1e-6 / 1.0001;
        for i in 1..=360_000u64 {
            c.block(5.0 + (i * 10_000) as f64 * actual + (i % 7) as f64 * 0.005, 10_000);
        }
        let n = 360_000 * 10_000 - 500_000;
        let off = c.moment(n) - (5.0 + n as f64 * actual);
        assert!(off.abs() < 1e-3, "{off}");
        assert_eq!(c.index(c.moment(n)), n);
    }
}
