//! Runs one device's acquisition: feeds its samples into a capture and, when several devices
//! record together, keeps them in step.

use crate::capture::{unitsize_for_channels, Capture};
use crate::devices::{AnalogTrigger, BlockRequest, BlockState, Driver};
use crate::engine::{self, AcqState, DeviceStart, Status};
use crate::trigger::{pretrigger_samples, Feeder, PRETRIGGER_CAP_BYTES};
use parking_lot::{Condvar, Mutex};
use std::cell::{Cell, RefCell};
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
    /// Devices with their own memory that are still being set up.
    preparing: Vec<bool>,
    silent: Vec<bool>,
    first: Option<Instant>,
    /// Devices whose trigger conditions may still be met.
    hunting: Vec<bool>,
    shot: Shot,
    /// Streaming devices without a kept sample yet, and when the last of the others began.
    uncovered: Vec<bool>,
    covered_from: f64,
}

/// Reaches a recording under way.
#[derive(Default)]
pub(crate) struct Control {
    pub stop: AtomicBool,
    /// Ends only the block under way, on a device that records into its own memory.
    interrupt: AtomicBool,
    /// New settings and pre-trigger share for a repeating run.
    next: Mutex<Option<(DeviceStart, f64)>>,
}

impl Control {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.interrupt.store(true, Ordering::SeqCst);
    }

    pub fn change(&self, settings: DeviceStart, pretrigger: f64) {
        *self.next.lock() = Some((settings, pretrigger));
        self.interrupt.store(true, Ordering::SeqCst);
    }
}

/// Shows a capture in place of the one before.
pub(crate) type Publish = Box<dyn Fn(Arc<Capture>) + Send>;

/// Devices recording together. Nothing is kept until every streaming device delivers samples
/// and those with their own memory are set up, so that one uploading its firmware doesn't leave the others with a long head start.
pub(crate) struct Group {
    epoch: Instant,
    gate: Mutex<Gate>,
    opened: Condvar,
    controls: Vec<Arc<Control>>,
    out_of_memory: AtomicBool,
    /// Whether to say that no trigger was possible any more; not after a stop by the user.
    tell_lost: AtomicBool,
}

impl Group {
    /// `streaming[i]` is false for a device that fills its own memory first and sends it afterwards.
    /// `hunting[i]` is true for a device with trigger conditions; the first one met starts all devices.
    pub fn new(streaming: Vec<bool>, hunting: Vec<bool>, controls: Vec<Arc<Control>>) -> Group {
        Group {
            epoch: Instant::now(),
            gate: Mutex::new(Gate {
                open: !streaming.contains(&true),
                silent: vec![false; streaming.len()],
                preparing: vec![false; streaming.len()],
                uncovered: streaming.clone(),
                covered_from: f64::NEG_INFINITY,
                waiting: streaming,
                first: None,
                shot: if hunting.contains(&true) { Shot::Waiting } else { Shot::Unused },
                hunting,
            }),
            opened: Condvar::new(),
            controls,
            out_of_memory: AtomicBool::new(false),
            tell_lost: AtomicBool::new(false),
        }
    }

    /// Device `i` has to be made ready before the others start.
    pub fn prepares(&self, i: usize) {
        let mut gate = self.gate.lock();
        gate.preparing[i] = true;
        gate.open = false;
    }

    fn ready(&self, i: usize) {
        let mut gate = self.gate.lock();
        gate.preparing[i] = false;
        self.open_when_complete(&mut gate);
    }

    fn shot(&self) -> Shot {
        self.gate.lock().shot
    }

    /// Reports a trigger of device `i`; returns the moment that counts, and whether it is this one. None if
    /// some device wasn't recording yet, so that every device holds the trigger.
    fn fire(&self, i: usize, moment: f64) -> Option<(f64, bool)> {
        let mut gate = self.gate.lock();
        if let Shot::Fired(t) = gate.shot {
            return Some((t, false));
        }
        if gate.uncovered.contains(&true) || moment < gate.covered_from {
            return None;
        }
        gate.shot = Shot::Fired(moment);
        // One still waiting for its own trigger records right away instead.
        for (_, c) in self.controls.iter().enumerate().filter(|(j, _)| *j != i) {
            c.interrupt.store(true, Ordering::SeqCst);
        }
        self.opened.notify_all();
        Some((moment, true))
    }

    /// Device `i` keeps samples from this moment on.
    fn covers(&self, i: usize, from: f64) {
        let mut gate = self.gate.lock();
        gate.uncovered[i] = false;
        gate.covered_from = gate.covered_from.max(from);
        self.opened.notify_all();
    }

    /// Waits until every streaming device keeps samples, so that a trigger counts for all of them.
    fn wait_covered(&self, stop: &AtomicBool) {
        let mut gate = self.gate.lock();
        while gate.uncovered.contains(&true) && !stop.load(Ordering::Relaxed) {
            self.opened.wait_for(&mut gate, Duration::from_millis(50));
        }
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
        if !gate.waiting.contains(&true) && !gate.preparing.contains(&true) {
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
            for j in 0..self.controls.len() {
                if std::mem::take(&mut gate.waiting[j]) {
                    gate.silent[j] = true;
                    self.controls[j].stop();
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
        gate.preparing[i] = false;
        self.open_when_complete(&mut gate);
        gate.uncovered[i] = false;
        gate.hunting[i] = false;
        if gate.shot == Shot::Waiting && !gate.hunting.contains(&true) {
            gate.shot = Shot::Lost;
            self.tell_lost.store(!self.controls[i].stop.load(Ordering::Relaxed) || gate.silent[i], Ordering::Relaxed);
            self.controls.iter().for_each(|c| c.stop());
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
    pub settings: DeviceStart,
    /// With the position of its channel among the recorded ones.
    pub analog_trigger: Option<(usize, AnalogTrigger)>,
    pub pretrigger: f64,
    pub pretrigger_time: f64,
    pub status: Arc<Mutex<Status>>,
    pub control: Arc<Control>,
    pub member: Option<Member>,
    /// Set for a repeating run.
    pub publish: Option<Publish>,
}

/// Shortest time between the captures of a repeating run; the screen doesn't show more.
const FRAME_TIME: Duration = Duration::from_millis(45);

impl Recording {
    /// Blocks until the capture is complete, stopped or failed.
    pub fn run(mut self) {
        if self.driver.block_mode() {
            let res = self.record_blocks();
            if let Some(m) = &self.member {
                m.group.leave(m.index);
            }
            return self.finish(res, false);
        }
        let unit = unitsize_for_channels(self.channels);
        let rate = self.settings.samplerate;
        let analog = self.capture.analog_snapshot();
        // Memory per digital sample, with the analog samples spread over them.
        let bytes = unit + (4.0 * analog.channel_count() as f64 / analog.timing().step).ceil() as usize;
        let (mut pre_samples, mut capped) = pretrigger_samples(self.pretrigger_time, rate, bytes);
        let member = self.member.as_ref();
        let hunts = self.hunts();
        // A device that fills its own memory begins with another one's trigger, unless it has conditions itself.
        let starts_late = member.is_some_and(|m| !m.streaming && !hunts && m.group.shot() != Shot::Unused);
        let follows = member.is_some_and(|m| m.group.shot() != Shot::Unused) && !starts_late;
        let slack = ((rate as f64 * SLACK_S) as u64).min(SLACK_BYTES / bytes as u64);
        if follows {
            let room = PRETRIGGER_CAP_BYTES / bytes as u64 - slack;
            capped |= pre_samples > room;
            pre_samples = pre_samples.min(room);
        }
        let capped = capped && self.settings.sample_limit == 0;
        let feeder = RefCell::new(Feeder::with_pulse(
            self.capture.clone(),
            unit,
            self.settings.sample_limit,
            &self.settings.trigger,
            self.settings.pulse_trigger.as_ref(),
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
        let stop = &self.control.stop;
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
                                match m.group.fire(m.index, clock.moment(at)) {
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
        self.finish(res, out_of_memory);
    }

    fn hunts(&self) -> bool {
        !self.settings.trigger.is_empty() || self.settings.pulse_trigger.is_some() || self.analog_trigger.is_some()
    }

    fn finish(&self, res: Result<(), String>, out_of_memory: bool) {
        let lost = |m: &Member| m.group.shot() == Shot::Lost && m.group.tell_lost.load(Ordering::Relaxed);
        let mut st = self.status.lock();
        st.armed_at = None;
        let of = if self.settings.name.is_empty() { String::new() } else { format!("{}: ", self.settings.name) };
        st.notice = self.driver.notice().map(|n| of + &n);
        if out_of_memory {
            st.notice = Some(st.notice.take().map_or(OUT_OF_MEMORY.into(), |n| format!("{OUT_OF_MEMORY} {n}")));
        } else if self.hunts() && self.member.as_ref().is_some_and(lost) {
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

    /// For a device that records into its own memory with its own trigger: one block, or in a
    /// repeating run one after another until stopped.
    fn record_blocks(&mut self) -> Result<(), String> {
        let hunts = self.hunts();
        let Recording { driver, capture, channels, settings, pretrigger, status, control, member, publish, .. } = self;
        let member = member.as_ref();
        let progress = |m: &str| status.lock().message = m.to_string();
        if let Some(m) = member {
            driver.make_ready(&BlockRequest { settings, pretrigger: *pretrigger }, &control.stop, &progress)?;
            progress("");
            m.group.ready(m.index);
            m.group.wait_open(&control.stop);
            if hunts {
                m.group.wait_covered(&control.stop);
            } else if m.group.shot() != Shot::Unused {
                status.lock().state = AcqState::Waiting;
                if !m.group.wait_fired(&control.stop) {
                    return Ok(());
                }
            }
        }
        loop {
            // Cleared before looking, so that whatever happens from here on ends the block below.
            control.interrupt.store(false, Ordering::SeqCst);
            if control.stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let new = control.next.lock().take();
            if let Some((new, pre)) = new {
                let checked = engine::prepare(&mut **driver, &new, pre);
                if checked.is_ok() {
                    (*settings, *pretrigger) = (new, pre);
                } else {
                    engine::prepare(&mut **driver, settings, *pretrigger)?;
                }
                let mut st = status.lock();
                st.rejected = checked.err();
                st.armed_at = None;
            }
            let fired = member.is_some_and(|m| matches!(m.group.shot(), Shot::Fired(_)));
            let mut now = settings.clone();
            if fired {
                now.trigger.clear();
                now.pulse_trigger = None;
                now.analog.iter_mut().for_each(|a| a.trigger = None);
            }
            let request = BlockRequest { settings: &now, pretrigger: if fired { 0.0 } else { *pretrigger } };
            // On the computer's clock: the first sample, and the trigger with what the others made of it.
            let first = Cell::new(None);
            let trigger = Cell::new(None);
            let on = |s: BlockState| {
                if let Some(m) = member {
                    let t = m.group.seconds();
                    match s {
                        BlockState::Started => first.set(Some(t)),
                        BlockState::Triggered => trigger.set(Some((t, m.group.fire(m.index, t)))),
                        BlockState::Armed => {}
                    }
                }
                let mut st = status.lock();
                let waiting = s == BlockState::Armed;
                if st.frames > 0 {
                    // Waiting for a moment between captures is not worth showing.
                    st.armed_at = waiting.then(Instant::now);
                } else {
                    st.state = if waiting { AcqState::Waiting } else { AcqState::Running };
                }
            };
            let started = Instant::now();
            let Some(block) = driver.capture_block(&request, &control.interrupt, &on, &progress)? else { continue };
            // Too early for the others, so it can't have been the common trigger.
            if matches!(trigger.get(), Some((_, None))) {
                continue;
            }
            let shown = if publish.is_some() { engine::new_capture(&**driver, now.samplerate).0 } else { capture.clone() };
            for (ch, samples) in block.analog.iter().enumerate() {
                shown.append_analog(ch, samples);
            }
            shown.append(&block.digital);
            let own = !matches!(trigger.get(), Some((_, Some((_, false)))));
            shown.set_trigger(block.trigger.filter(|_| own));
            if let Some(m) = member {
                let period = (1.0 + m.ppm / 1e6) / now.samplerate as f64;
                *m.began.lock() = trigger.get().zip(block.trigger).map(|((t, _), at)| t - at as f64 * period).or(first.get());
            }
            let Some(publish) = publish else { return Ok(()) };
            debug_assert_eq!(*channels, driver.channels());
            publish(shown);
            {
                let mut st = status.lock();
                st.frames += 1;
                st.state = AcqState::Running;
                st.armed_at = None;
            }
            while started.elapsed() < FRAME_TIME && !control.interrupt.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::trigger::{Condition, TriggerTerm};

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
        let controls: Vec<Arc<Control>> = setups.iter().map(|_| Arc::default()).collect();
        let group = Arc::new(Group::new(
            setups.iter().map(|s| s.memory.is_none()).collect(),
            setups.iter().map(|s| s.trigger.is_some()).collect(),
            controls.clone(),
        ));
        let threads: Vec<_> = setups
            .iter()
            .zip(controls)
            .enumerate()
            .map(|(index, (s, control))| {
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
                    settings: DeviceStart {
                        samplerate: s.rate,
                        sample_limit: (limit_s * s.rate as f64) as u64,
                        trigger: s.trigger.iter().map(|&channel| TriggerTerm { channel, condition: Condition::Rising }).collect(),
                        ..Default::default()
                    },
                    analog_trigger: None,
                    pretrigger: pre,
                    pretrigger_time: 0.0,
                    status: status.clone(),
                    control,
                    publish: None,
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

    /// Finishes two blocks and fails in the third.
    struct Unplugged(u8);

    impl Driver for Unplugged {
        fn channels(&self) -> usize {
            8
        }
        fn block_mode(&self) -> bool {
            true
        }
        fn capture_block(
            &mut self,
            _: &BlockRequest,
            _: &AtomicBool,
            on: &dyn Fn(BlockState),
            _: &dyn Fn(&str),
        ) -> Result<Option<crate::devices::Block>, String> {
            on(BlockState::Started);
            self.0 += 1;
            if self.0 == 3 {
                return Err("unplugged".into());
            }
            Ok(Some(crate::devices::Block { digital: vec![self.0; 100], analog: vec![], trigger: None }))
        }
        fn acquire(&mut self, _: u64, _: &mut dyn FnMut(&[u8]) -> bool, _: &AtomicBool, _: &dyn Fn(&str)) -> Result<(), String> {
            unreachable!()
        }
    }

    #[test]
    fn a_repeating_run_ends_with_the_device_error() {
        let (status, seen) = (Arc::<Mutex<Status>>::default(), Arc::<Mutex<Vec<(u64, u64)>>>::default());
        let shown = seen.clone();
        let empty = Arc::new(Capture::new(RATE, 8));
        Recording {
            driver: Box::new(Unplugged(0)),
            capture: empty.clone(),
            channels: 8,
            settings: DeviceStart { samplerate: RATE, ..Default::default() },
            analog_trigger: None,
            pretrigger: 0.0,
            pretrigger_time: 0.0,
            status: status.clone(),
            control: Arc::default(),
            member: None,
            publish: Some(Box::new(move |c| shown.lock().push((c.snapshot().get(0), c.len())))),
        }
        .run();
        assert_eq!((&*seen.lock(), empty.len()), (&vec![(1, 100), (2, 100)], 0));
        let st = status.lock();
        assert_eq!((st.state.clone(), st.message.as_str(), st.frames), (AcqState::Error, "unplugged", 2));
    }

    /// Takes a while to set up, then records at once.
    struct Slow(Duration);

    impl Driver for Slow {
        fn channels(&self) -> usize {
            8
        }
        fn block_mode(&self) -> bool {
            true
        }
        fn make_ready(&mut self, _: &BlockRequest, _: &AtomicBool, _: &dyn Fn(&str)) -> Result<(), String> {
            std::thread::sleep(self.0);
            if self.0.is_zero() { Err("no firmware".into()) } else { Ok(()) }
        }
        fn capture_block(
            &mut self,
            _: &BlockRequest,
            _: &AtomicBool,
            on: &dyn Fn(BlockState),
            _: &dyn Fn(&str),
        ) -> Result<Option<crate::devices::Block>, String> {
            on(BlockState::Started);
            Ok(Some(crate::devices::Block { digital: vec![1; 100], analog: vec![], trigger: None }))
        }
        fn acquire(&mut self, _: u64, _: &mut dyn FnMut(&[u8]) -> bool, _: &AtomicBool, _: &dyn Fn(&str)) -> Result<(), String> {
            unreachable!()
        }
    }

    #[test]
    fn no_device_triggers_before_a_slow_one_is_ready() {
        // The second one fails to get ready; the other still records.
        for setup_ms in [600, 0] {
            let controls: Vec<Arc<Control>> = vec![Arc::default(), Arc::default()];
            let group = Arc::new(Group::new(vec![true, false], vec![true, false], controls.clone()));
            group.prepares(1);
            let ticker = Ticker { group: group.clone(), starts_after: 0.0, block: 1000, latency: Duration::ZERO, memory: None, ends_after: None, rate: RATE };
            let make = |driver: Box<dyn Driver>, index: usize, channels: usize, trigger: Vec<TriggerTerm>| {
                let (capture, status, began) = (Arc::new(Capture::new(RATE, channels)), Arc::<Mutex<Status>>::default(), Arc::default());
                let run = Recording {
                    driver,
                    capture: capture.clone(),
                    channels,
                    settings: DeviceStart { samplerate: RATE, sample_limit: 20_000, trigger, ..Default::default() },
                    analog_trigger: None,
                    pretrigger: 0.0,
                    pretrigger_time: 0.0,
                    status: status.clone(),
                    control: controls[index].clone(),
                    member: Some(Member { group: group.clone(), index, began: Arc::clone(&began), streaming: index == 0, ppm: 0.0 }),
                    publish: None,
                };
                (std::thread::spawn(move || run.run()), capture, status, began)
            };
            // Bit 14 of the time in microseconds changes every 16 ms.
            let a = make(Box::new(ticker), 0, 64, vec![TriggerTerm { channel: 14, condition: Condition::Rising }]);
            let b = make(Box::new(Slow(Duration::from_millis(setup_ms))), 1, 8, vec![]);
            a.0.join().unwrap();
            b.0.join().unwrap();
            assert_eq!((a.2.lock().state.clone(), a.1.len()), (AcqState::Done, 20_000));
            if setup_ms == 0 {
                let st = b.2.lock();
                assert_eq!((&st.state, st.message.as_str()), (&AcqState::Error, "no firmware"));
                continue;
            }
            let Shot::Fired(at) = group.shot() else { panic!("no trigger") };
            let began: f64 = b.3.lock().unwrap();
            assert!(at >= 0.6 && (began - at).abs() < 0.1, "trigger at {at}, slow device from {began}");
        }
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
