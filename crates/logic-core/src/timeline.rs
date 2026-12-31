//! Lines up the recordings of several devices on one time axis.
//!
//! Each device has its own clock, sample rate and starting moment. The axis counts samples of
//! one device, the clock device, from the earliest sample any of them recorded, so positions on
//! it are never negative. Everything that converts between a device's own sample numbers and
//! the axis does so through [`Placement`].

use crate::capture::{Snapshot, MAX_CHANNELS};
use crate::decoders::Annotation;

/// Most devices recorded together: a channel number has to fit in a byte.
pub const MAX_DEVICES: usize = 4;
/// Analog channel numbers set aside for each device.
pub const ANALOG_PER_DEVICE: usize = 16;

/// Absorbs rounding in the last digits, far below one sample.
const EPS: f64 = 1e-6;

/// Device and channel on that device for a channel number.
pub fn split_channel(channel: u8) -> (usize, u8) {
    (channel as usize / MAX_CHANNELS, channel % MAX_CHANNELS as u8)
}

pub fn join_channel(device: usize, channel: u8) -> u8 {
    (device * MAX_CHANNELS) as u8 + channel
}

pub fn split_analog(channel: usize) -> (usize, usize) {
    (channel / ANALOG_PER_DEVICE, channel % ANALOG_PER_DEVICE)
}

pub fn join_analog(device: usize, channel: usize) -> usize {
    device * ANALOG_PER_DEVICE + channel
}

/// Where a device's samples sit on the axis: sample `n` is at `offset + n * step`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub offset: f64,
    pub step: f64,
}

impl Placement {
    pub const IDENTITY: Placement = Placement { offset: 0.0, step: 1.0 };

    pub fn new(offset: f64, axis_rate: u64, rate: u64, ppm: f64) -> Placement {
        Placement { offset, step: axis_rate.max(1) as f64 / rate.max(1) as f64 * (1.0 + ppm / 1e6) }
    }

    pub fn is_identity(&self) -> bool {
        *self == Self::IDENTITY
    }

    pub fn exact(&self, sample: f64) -> f64 {
        self.offset + sample * self.step
    }

    /// First axis position at which device sample `sample` is the current one.
    pub fn to_axis(&self, sample: u64) -> u64 {
        if self.is_identity() {
            return sample;
        }
        (self.exact(sample as f64) - EPS).ceil().max(0.0) as u64
    }

    pub fn local(&self, pos: f64) -> f64 {
        (pos - self.offset) / self.step
    }

    /// Device sample current at axis position `pos`; None before the device's first sample.
    pub fn sample_at(&self, pos: u64) -> Option<u64> {
        if self.is_identity() {
            return Some(pos);
        }
        let l = (self.local(pos as f64) + EPS).floor();
        (l >= 0.0).then_some(l as u64)
    }

    /// Device samples starting inside axis range `[start, end)`.
    pub fn range(&self, start: u64, end: u64) -> (u64, u64) {
        if self.is_identity() {
            return (start, end);
        }
        let first = |p: u64| if p == u64::MAX { u64::MAX } else { (self.local(p as f64) - EPS).ceil().max(0.0) as u64 };
        (first(start), first(end))
    }

    /// Moves spans given in device samples to the axis.
    pub fn place_spans<'a>(&self, spans: impl Iterator<Item = (&'a mut u64, &'a mut u64)>) {
        if self.is_identity() {
            return;
        }
        for (start, end) in spans {
            (*start, *end) = (self.to_axis(*start), self.to_axis(*end));
        }
    }

    pub fn place(&self, mut anns: Vec<Annotation>) -> Vec<Annotation> {
        self.place_spans(anns.iter_mut().map(|a| (&mut a.start, &mut a.end)));
        anns
    }

    pub fn place_rows(&self, rows: &[Vec<Annotation>]) -> Vec<Vec<Annotation>> {
        rows.iter().map(|r| self.place(r.clone())).collect()
    }
}

/// One device's recording and its place on the axis.
#[derive(Clone)]
pub struct Part {
    pub name: String,
    pub snap: Snapshot,
    pub at: Placement,
}

impl Part {
    /// First axis position after the recording.
    pub fn end(&self) -> u64 {
        if self.snap.len == 0 { 0 } else { self.at.to_axis(self.snap.len) }
    }
}

/// Immutable view of everything recorded, on one axis.
#[derive(Clone)]
pub struct Timeline {
    pub parts: Vec<Part>,
    /// Samples of the axis per second.
    pub samplerate: u64,
    pub trigger: Option<u64>,
}

impl Timeline {
    pub fn single(snap: Snapshot) -> Timeline {
        Timeline {
            samplerate: snap.meta.samplerate,
            trigger: snap.meta.trigger,
            parts: vec![Part { name: String::new(), snap, at: Placement::IDENTITY }],
        }
    }

    pub fn len(&self) -> u64 {
        self.parts.iter().map(Part::end).max().unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn part(&self, device: usize) -> Option<&Part> {
        self.parts.get(device)
    }

    /// The part recording `channel` and the channel's mask there.
    pub fn channel(&self, channel: u8) -> Option<(&Part, u64)> {
        let (device, ch) = split_channel(channel);
        let part = self.parts.get(device)?;
        ((ch as usize) < part.snap.meta.channels && part.snap.meta.is_recorded(ch as usize)).then(|| (part, 1u64 << ch))
    }

    /// Level of `channel` at `pos`; None where its device recorded nothing.
    pub fn level(&self, channel: u8, pos: u64) -> Option<bool> {
        let (p, mask) = self.channel(channel)?;
        let i = p.at.sample_at(pos)?;
        (i < p.snap.len).then(|| p.snap.get(i) & mask != 0)
    }

    /// Level that `channel` changes to exactly at `pos`, if it does.
    pub fn change_at(&self, channel: u8, pos: u64) -> Option<bool> {
        let (p, mask) = self.channel(channel)?;
        let i = p.at.sample_at(pos).filter(|&i| i > 0 && i < p.snap.len && p.at.to_axis(i) == pos)?;
        let v = p.snap.get(i);
        ((v ^ p.snap.get(i - 1)) & mask != 0).then(|| v & mask != 0)
    }

    /// Lowest sample rate among the devices of these channels, which limits how exact a time between them is.
    pub fn slowest_rate(&self, channels: &[u8]) -> u64 {
        channels.iter().filter_map(|&c| Some(self.channel(c)?.0.snap.meta.samplerate)).min().unwrap_or(self.samplerate)
    }

    /// Stretch of the axis that the devices of all these channels recorded.
    pub fn common_range(&self, channels: &[u8]) -> (u64, u64) {
        channels.iter().filter_map(|&c| Some(self.channel(c)?.0)).fold((0, self.len()), |(lo, hi), p| (lo.max(p.at.to_axis(0)), hi.min(p.end())))
    }

    /// What to call a channel in a message: with several devices, the device as well.
    pub fn label(&self, channel: u8) -> String {
        let (device, ch) = split_channel(channel);
        match self.parts.get(device) {
            Some(p) if self.parts.len() > 1 => format!("{} D{ch}", p.name),
            _ => format!("D{channel}"),
        }
    }

    /// First change of `channel` after `from`.
    pub fn next_change(&self, channel: u8, from: u64) -> Option<u64> {
        let (p, mask) = self.channel(channel)?;
        let mut i = p.at.sample_at(from).unwrap_or(0);
        loop {
            i = p.snap.next_change(mask, i)?;
            // With a stretched clock two samples can share a position.
            let pos = p.at.to_axis(i);
            if pos > from {
                return Some(pos);
            }
        }
    }

    /// Last change of `channel` at or before `from`.
    pub fn prev_change(&self, channel: u8, from: u64) -> Option<u64> {
        let (p, mask) = self.channel(channel)?;
        let i = p.at.sample_at(from)?;
        p.snap.prev_change(mask, i).map(|i| p.at.to_axis(i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Capture;

    #[test]
    fn channel_numbers_keep_the_first_device_unchanged() {
        assert_eq!((split_channel(5), split_channel(64), split_channel(255)), ((0, 5), (1, 0), (3, 63)));
        assert_eq!((join_channel(0, 7), join_channel(3, 63)), (7, 255));
        assert_eq!((split_analog(1), split_analog(join_analog(2, 3))), ((0, 1), (2, 3)));
    }

    #[test]
    fn positions_convert_both_ways_over_hours_and_with_drift() {
        for (rate, ppm, offset) in [(4_000_000, 0.0, 0.0), (4_000_000, 50.0, 123.456), (20_000_000, -90.0, 7.0), (3_000_000, 999.0, 1e9), (20_000_000, 50.0, 0.25)] {
            let p = Placement::new(offset, 20_000_000, rate, ppm);
            // Up to five hours.
            for n in [0u64, 1, 2, 3, 999, 1_000_001, 7_777_777_777, rate * 3600 * 5] {
                let pos = p.to_axis(n);
                let back = p.sample_at(pos).unwrap();
                assert!(back == n || (p.step < 1.0 && back == n + 1), "{n} -> {pos} -> {back} ({p:?})");
                assert!((pos as f64 - p.exact(n as f64)) < 1.0 && pos as f64 >= p.exact(n as f64) - 1e-3);
            }
        }
        let late = Placement::new(100.0, 10, 10, 0.0);
        assert_eq!((late.sample_at(99), late.sample_at(100)), (None, Some(0)));
        assert_eq!(late.range(50, 103), (0, 3));
        assert_eq!(late.range(0, u64::MAX), (0, u64::MAX));
    }

    #[test]
    fn edges_are_found_across_devices() {
        let fast = Capture::new(1000, 8);
        fast.append(&(0..1000).map(|i| (i >= 500) as u8).collect::<Vec<_>>());
        let slow = Capture::new(100, 8);
        slow.append(&(0..100).map(|i| ((i >= 20 && i < 30) as u8) << 2).collect::<Vec<_>>());
        let t = Timeline {
            samplerate: 1000,
            trigger: None,
            parts: vec![
                Part { name: "a".into(), snap: fast.snapshot(), at: Placement::IDENTITY },
                Part { name: "b".into(), snap: slow.snapshot(), at: Placement::new(300.0, 1000, 100, 0.0) },
            ],
        };
        assert_eq!(t.len(), 1300);
        assert_eq!(t.next_change(0, 0), Some(500));
        assert_eq!((t.next_change(66, 0), t.next_change(66, 500), t.next_change(66, 600)), (Some(500), Some(600), None));
        assert_eq!((t.prev_change(66, 599), t.prev_change(66, 600), t.prev_change(66, 200)), (Some(500), Some(600), None));
        assert_eq!((t.level(66, 299), t.level(66, 300), t.level(66, 555), t.level(0, 1200)), (None, Some(false), Some(true), None));
        assert!(t.channel(72).is_none() && t.channel(130).is_none());
    }
}
