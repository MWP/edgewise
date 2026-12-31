//! Runs one device's acquisition: feeds its samples into a capture and, when several devices
//! record together, keeps them in step.

use crate::capture::{unitsize_for_channels, Capture};
use crate::devices::Driver;
use crate::engine::{AcqState, Status};
use crate::trigger::{pretrigger_samples, Feeder, PulseTrigger, TriggerTerm};
use parking_lot::{Condvar, Mutex};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long the first device to deliver samples waits for the others.
const SILENT_AFTER: Duration = Duration::from_secs(10);
const OUT_OF_MEMORY: &str = "Stopped because the computer was running out of memory. Everything recorded up to then was kept.";

struct Gate {
    open: bool,
    /// Streaming devices that have not delivered samples yet.
    waiting: Vec<bool>,
    silent: Vec<bool>,
    first: Option<Instant>,
}

/// Devices recording together. Nothing is kept until every streaming device delivers samples,
/// so that one uploading its firmware doesn't leave the others with a long head start.
pub(crate) struct Group {
    epoch: Instant,
    gate: Mutex<Gate>,
    opened: Condvar,
    stops: Vec<Arc<AtomicBool>>,
    out_of_memory: AtomicBool,
}

impl Group {
    /// `streaming[i]` is false for a device that fills its own memory first and sends it afterwards.
    pub fn new(streaming: Vec<bool>, stops: Vec<Arc<AtomicBool>>) -> Group {
        Group {
            epoch: Instant::now(),
            gate: Mutex::new(Gate {
                open: !streaming.contains(&true),
                silent: vec![false; streaming.len()],
                waiting: streaming,
                first: None,
            }),
            opened: Condvar::new(),
            stops,
            out_of_memory: AtomicBool::new(false),
        }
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

pub(crate) struct Member {
    pub group: Arc<Group>,
    pub index: usize,
    /// Moment of the first kept sample, in seconds on the computer's clock.
    pub began: Arc<Mutex<Option<f64>>>,
    pub streaming: bool,
}

pub(crate) struct Recording {
    pub driver: Box<dyn Driver>,
    pub capture: Arc<Capture>,
    pub channels: usize,
    pub samplerate: u64,
    pub sample_limit: u64,
    pub trigger: Vec<TriggerTerm>,
    pub pulse_trigger: Option<PulseTrigger>,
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
        let (pre_samples, capped) = pretrigger_samples(self.pretrigger_time, rate, unit);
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
        let status = &self.status;
        let stop = &self.stop;
        let member = self.member.as_ref();
        if let Some(m) = member.filter(|m| !m.streaming) {
            m.group.wait_open(stop);
            *m.began.lock() = Some(m.group.seconds());
        }
        let mut announced = false;
        let mut seen = 0u64;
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
                    f.discard_analog();
                    return !stop.load(Ordering::Relaxed);
                }
                // Blocks arrive late, never early, so the earliest estimate is the closest.
                seen += (d.len() / unit) as u64;
                let began = m.group.seconds() - seen as f64 / rate as f64;
                let mut best = m.began.lock();
                *best = Some(best.map_or(began, |b| b.min(began)));
            }
            if !announced {
                status.lock().state = if f.armed() { AcqState::Waiting } else { AcqState::Running };
                announced = true;
            }
            let was_armed = f.armed();
            let more = f.push(d);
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
        if let Some(m) = member {
            m.group.leave(m.index);
            if m.group.gate.lock().silent[m.index] {
                res = Err(format!("Sent nothing for {} s, so the capture went on without it", SILENT_AFTER.as_secs()));
            }
        }
        let mut st = status.lock();
        if out_of_memory {
            st.notice = Some(OUT_OF_MEMORY.into());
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
