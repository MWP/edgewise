//! Bulk IN streaming for fast USB devices: one thread keeps transfers queued while another
//! unpacks and stores the samples, so that a slow moment there doesn't lose data.

use nusb::transfer::{Buffer, Bulk, Completion, In, TransferError};
use nusb::Endpoint;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TrySendError};
use std::time::{Duration, Instant};

/// Transfers that may wait to be unpacked.
pub(super) const INGEST_CHANNEL_CAPACITY: usize = 64;
const SPARE_BUFFERS: usize = 4;

pub(super) trait BulkInStream: Send {
    fn submit(&mut self, buf: Buffer);
    fn pending(&self) -> usize;
    fn wait_next_complete(&mut self, timeout: Duration) -> Option<Completion>;
    fn cancel_all(&mut self);
}

impl BulkInStream for Endpoint<Bulk, In> {
    fn submit(&mut self, buf: Buffer) {
        Endpoint::submit(self, buf);
    }

    fn pending(&self) -> usize {
        Endpoint::pending(self)
    }

    fn wait_next_complete(&mut self, timeout: Duration) -> Option<Completion> {
        Endpoint::wait_next_complete(self, timeout)
    }

    fn cancel_all(&mut self) {
        Endpoint::cancel_all(self);
    }
}

enum Next {
    Done(Completion),
    Stopped,
    TimedOut,
}

fn wait_next_or_stop<S: BulkInStream>(
    stream: &mut S,
    stop: &AtomicBool,
    reader_stop: &AtomicBool,
    timeout: Duration,
) -> Next {
    let deadline = Instant::now() + timeout;
    loop {
        if stop.load(Ordering::Relaxed) || reader_stop.load(Ordering::Relaxed) {
            return Next::Stopped;
        }
        if stream.pending() == 0 {
            return Next::TimedOut;
        }
        let now = Instant::now();
        if now >= deadline {
            return Next::TimedOut;
        }
        let wait = (deadline - now).min(Duration::from_millis(25));
        if let Some(c) = stream.wait_next_complete(wait) {
            return Next::Done(c);
        }
    }
}

/// Turns raw USB data into samples, keeping what is split across transfers.
pub(super) trait Unpack {
    fn push<'a>(&'a mut self, input: &'a [u8]) -> &'a [u8];
}

/// Reads the queued transfers of `stream` on a thread of their own and passes the unpacked
/// samples to `sink` until it returns false or `stop` is set.
#[allow(clippy::too_many_arguments)]
pub(super) fn stream_bulk_in<S: BulkInStream>(
    mut stream: S,
    size: usize,
    active_channels: usize,
    unpacker: &mut impl Unpack,
    stall: Duration,
    channel_cap: usize,
    sink: &mut dyn FnMut(&[u8]) -> bool,
    stop: &AtomicBool,
) -> Result<(), String> {
    let (data_tx, data_rx) = mpsc::sync_channel::<Buffer>(channel_cap);
    let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Buffer>(channel_cap + SPARE_BUFFERS);
    for _ in 0..SPARE_BUFFERS {
        let _ = recycle_tx.try_send(Buffer::new(size));
    }
    let reader_stop = AtomicBool::new(false);

    std::thread::scope(|scope| {
        let reader_stop_ref = &reader_stop;
        let reader = std::thread::Builder::new()
            .name("usb-reader".into())
            .spawn_scoped(scope, move || -> Result<(), String> {
                let mut received_bytes = 0u64;
                let mut error: Option<String> = None;
                let mut result = Ok(());

                loop {
                    match wait_next_or_stop(&mut stream, stop, reader_stop_ref, stall) {
                        Next::Stopped => break,
                        Next::TimedOut => {
                            let samples = received_bytes.saturating_mul(8) / active_channels.max(1) as u64;
                            let why = error.take().map(|e| format!(" ({e})")).unwrap_or_default();
                            result = Err(super::stall_message(samples, &why));
                            break;
                        }
                        Next::Done(mut c) => match c.status {
                            Err(TransferError::Disconnected) => {
                                result = Err("Device disconnected".into());
                                break;
                            }
                            Err(e) => {
                                error = Some(format!("USB {e}"));
                                c.buffer.clear();
                                stream.submit(c.buffer);
                            }
                            Ok(()) => {
                                if c.buffer.is_empty() {
                                    c.buffer.clear();
                                    stream.submit(c.buffer);
                                    continue;
                                }
                                received_bytes += c.buffer.len() as u64;
                                if !stop.load(Ordering::Relaxed) && !reader_stop_ref.load(Ordering::Relaxed) {
                                    let next = recycle_rx.try_recv().unwrap_or_else(|_| Buffer::new(size));
                                    stream.submit(next);
                                }
                                match data_tx.try_send(c.buffer) {
                                    Ok(()) => {}
                                    Err(TrySendError::Disconnected(_)) => break,
                                    Err(TrySendError::Full(buf)) => {
                                        if data_tx.send(buf).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        },
                    }
                }

                // Close the data channel first so the ingest thread drains any
                // buffered chunks and finishes while we reap cancelled URBs.
                drop(data_tx);
                stream.cancel_all();
                let drain_deadline = Instant::now() + Duration::from_millis(500);
                while stream.pending() > 0 {
                    let Some(rem) = drain_deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    if stream.wait_next_complete(rem).is_none() {
                        break;
                    }
                }
                result
            })
            .map_err(|e| format!("Spawning USB reader thread: {e}"))?;

        let mut sink_done = false;
        while let Ok(mut buf) = data_rx.recv() {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let unpacked = unpacker.push(&buf);
            let more = unpacked.is_empty() || sink(unpacked);
            buf.clear();
            let _ = recycle_tx.try_send(buf);
            if !more {
                sink_done = true;
                break;
            }
        }
        reader_stop.store(true, Ordering::Relaxed);
        drop(data_rx);
        drop(recycle_tx);
        let reader_res = reader.join().unwrap_or(Err("USB reader thread panicked".into()));
        if sink_done || stop.load(Ordering::Relaxed) {
            Ok(())
        } else {
            reader_res
        }
    })
}
