// SPDX-License-Identifier: GPL-3.0-or-later
// Adapted from ScarlettPort.

//! Device-local scratch buffers shared by recordings. Callers initialize
//! everything they read. General-purpose `Host::uav_buffer` still provides
//! fresh storage to consumers that rely on its initial contents.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use super::{Host, ID3D12Resource, Spare, give_batch_buffers, now_ms};

pub(super) type Buffer = (ID3D12Resource, u64);
pub(super) const ALIGNMENT: u64 = 64 << 10;
const MAX_ITEM: u64 = 16 << 20;
const WARM_FLOOR: u64 = 16 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reuse {
    Scratch,
    Batch,
    Discard,
}

struct UavSpare<T> {
    buffers: Spare<T>,
    low: Option<u64>,
    since: u64,
}

impl<T> UavSpare<T> {
    const fn new() -> Self {
        Self {
            buffers: Spare::new(),
            low: None,
            since: 0,
        }
    }

    fn take(&mut self, size: u64) -> Option<T> {
        let buffer = self.buffers.take(size)?;
        let bytes = self.buffers.bytes;
        self.low = Some(self.low.map_or(bytes, |low| low.min(bytes)));
        Some(buffer)
    }

    /// Moves surplus resources to the caller for release outside the lock.
    fn trim_to(&mut self, floor: u64) -> Vec<(T, u64)> {
        let mut n = 0;
        for (_, size) in &self.buffers.kept {
            if self.buffers.bytes <= floor {
                break;
            }
            self.buffers.bytes -= size;
            n += 1;
        }
        let bytes = self.buffers.bytes;
        self.low = self.low.map(|low| low.min(bytes));
        self.buffers.kept.drain(..n).collect()
    }

    fn trim_idle(&mut self, now: u64) -> Vec<(T, u64)> {
        if now.saturating_sub(self.since) < crate::vram::TRIM_AFTER_MS {
            return Vec::new();
        }
        self.since = now;
        let bytes = self.buffers.bytes;
        let unused = self.low.replace(bytes).unwrap_or(0);
        self.trim_to(bytes.saturating_sub(unused).max(WARM_FLOOR))
    }
}

struct Retired<T> {
    fence: u64,
    buffers: Vec<(T, u64)>,
    reuse: Reuse,
}

struct Retirements<T> {
    pending: Mutex<Vec<Retired<T>>>,
    completed: AtomicU64,
}

impl<T> Retirements<T> {
    const fn new() -> Self {
        Self {
            pending: Mutex::new(Vec::new()),
            completed: AtomicU64::new(0),
        }
    }

    /// Returns whether the new entry needs a worker wake. Check completion
    /// again under the queue lock in case it advanced while enqueuing.
    fn enqueue(&self, entry: Retired<T>) -> bool {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let fence = entry.fence;
        pending.push(entry);
        fence <= self.completed.load(Ordering::Acquire)
    }

    /// A completed retirement can be queued on either side of this update.
    /// After publishing, check the same queue used by `enqueue`.
    fn advance(&self, completed: u64) -> bool {
        self.completed.fetch_max(completed, Ordering::AcqRel) < completed
            && self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|entry| entry.fence <= completed)
    }
}

static UAV_SPARE: Mutex<UavSpare<ID3D12Resource>> = Mutex::new(UavSpare::new());
static RETIRED_UAVS: Retirements<ID3D12Resource> = Retirements::new();
static DRAIN_QUEUED: AtomicBool = AtomicBool::new(false);
static DRAIN_UNSCHEDULED: AtomicBool = AtomicBool::new(false);
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UAV_POOL").is_none_or(|v| v != "0"))
}

/// The source port's 64 KiB exact-width classes, up to 16 MiB. Larger
/// scratch buffers use 64 KiB alignment and go away after their fence.
pub(super) fn bucket_size(size: u64) -> Option<u64> {
    let size = size.max(ALIGNMENT);
    if size <= MAX_ITEM && enabled() {
        Some(size.next_power_of_two())
    } else {
        size.checked_next_multiple_of(ALIGNMENT)
    }
}

pub(super) fn card_budget_bytes() -> u64 {
    if enabled() { ALIGNMENT } else { 256 }
}

/// Gives a scratch consumer exclusive use of a COMMON-state buffer.
#[track_caller]
pub(super) fn take_uav(host: &Host, size: u64, later: bool) -> Option<ID3D12Resource> {
    if RETIRED_UAVS.completed.load(Ordering::Acquire) == u64::MAX {
        return None;
    }
    if enabled() && size <= MAX_ITEM {
        let mut spare = UAV_SPARE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(buffer) = spare.take(size) {
            HITS.fetch_add(1, Ordering::Relaxed);
            return Some(buffer);
        }
    }
    MISSES.fetch_add(1, Ordering::Relaxed);
    if later {
        host.later_uav_buffer(size)
    } else {
        host.uav_buffer(size)
    }
}

fn give_uavs(buffers: Vec<Buffer>, reuse: Reuse) -> Vec<Buffer> {
    match reuse {
        Reuse::Discard => buffers,
        Reuse::Batch => give_batch_buffers(buffers),
        Reuse::Scratch if !enabled() => buffers,
        Reuse::Scratch => {
            let limit = if crate::residency::limited_host_ram() {
                128 << 20
            } else {
                256 << 20
            };
            let mut overflow = Vec::new();
            let mut spare = UAV_SPARE.lock().unwrap_or_else(|e| e.into_inner());
            for (buffer, size) in buffers {
                let rejected = if size <= MAX_ITEM {
                    spare.buffers.give(buffer, size, limit)
                } else {
                    Some(buffer)
                };
                if let Some(buffer) = rejected {
                    overflow.push((buffer, size));
                }
            }
            overflow
        }
    }
}

/// Called after the recording has relinquished ownership. Fence 0 means
/// the buffers were never submitted. No Release occurs here, even when the
/// caller holds another lock or the spare pool is full.
pub(super) fn retire_uavs(buffers: Vec<Buffer>, fence: u64, reuse: Reuse) {
    if buffers.is_empty() {
        return;
    }
    let completed = RETIRED_UAVS.completed.load(Ordering::Acquire);
    let (buffers, reuse) = if completed != u64::MAX && fence <= completed {
        (give_uavs(buffers, reuse), Reuse::Discard)
    } else {
        (buffers, reuse)
    };
    if !buffers.is_empty()
        && RETIRED_UAVS.enqueue(Retired {
            fence,
            buffers,
            reuse,
        })
    {
        request_drain();
    }
}

fn request_drain() {
    if DRAIN_QUEUED.swap(true, Ordering::AcqRel) {
        return;
    }
    // Retirement can be called with outer locks held, including during a
    // synchronous list reset. If the worker is unavailable, defer the
    // inline drain to the caller that has released those locks.
    let drain = || {
        // A new arrival can schedule a follow-up while this job runs.
        DRAIN_QUEUED.store(false, Ordering::Release);
        release_completed();
    };
    if super::try_later(Box::new(drain)).is_err() {
        DRAIN_UNSCHEDULED.store(true, Ordering::Release);
        DRAIN_QUEUED.store(false, Ordering::Release);
    }
}

pub(crate) fn drain_uavs_if_unscheduled() {
    if DRAIN_UNSCHEDULED.swap(false, Ordering::AcqRel) {
        release_completed();
    }
}

fn take_completed<T>(pending: &mut Vec<Retired<T>>, completed: u64) -> Vec<Retired<T>> {
    // Recordings can be relinquished in a different order from submission.
    pending
        .extract_if(.., |entry| entry.fence <= completed)
        .collect()
}

/// Publishes the drawing queue's actual progress, even on a path that
/// cannot release resources because its caller holds a Host lock.
pub(super) fn note_completed(host: &Host) {
    // SAFETY: the fence belongs to this device and drawing queue.
    let completed = unsafe { host.fence.GetCompletedValue() };
    if RETIRED_UAVS.advance(completed) {
        request_drain();
    }
}

/// Runs outside Host and pool locks.
pub(super) fn drain_retired_uavs(host: &Host) {
    // SAFETY: the fence belongs to this device and drawing queue.
    let completed = unsafe { host.fence.GetCompletedValue() };
    RETIRED_UAVS
        .completed
        .fetch_max(completed, Ordering::AcqRel);
    release_completed();
}

fn release_completed() {
    let completed = RETIRED_UAVS.completed.load(Ordering::Acquire);
    let ready = {
        let mut pending = RETIRED_UAVS
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        take_completed(&mut pending, completed)
    };
    let mut freed = Vec::new();
    for entry in ready {
        if completed == u64::MAX {
            // The device has been removed.
            freed.extend(entry.buffers);
        } else {
            freed.extend(give_uavs(entry.buffers, entry.reuse));
        }
    }
    drop(freed);
}

fn trimmed(buffers: Vec<Buffer>) {
    let bytes = buffers.iter().map(|(_, size)| *size).sum();
    crate::vram::TRIMMED[0].fetch_add(bytes, Ordering::Relaxed);
    retire_uavs(buffers, 0, Reuse::Discard);
}

pub(super) fn trim_uav_spare_pressure() {
    let floor = if crate::commit::low()
        || crate::residency::critical_commit()
        || crate::residency::limited_host_ram()
    {
        0
    } else {
        WARM_FLOOR
    };
    let buffers = UAV_SPARE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .trim_to(floor);
    trimmed(buffers);
}

/// Uses the sweep's existing VRAM sample. Trimming queues releases on the
/// worker, since the sweep can run with the submission lock held.
pub(super) fn sweep_uav_spare(video: Option<[u64; 4]>) {
    if !enabled() {
        return;
    }
    let pressure = video.filter(|m| m[0] != 0).map_or(0, |[budget, used, ..]| {
        u128::from(used) * 100 / u128::from(budget)
    });
    let buffers = {
        let mut spare = UAV_SPARE.lock().unwrap_or_else(|e| e.into_inner());
        if pressure >= 95 {
            spare.trim_to(0)
        } else if pressure >= 88 {
            spare.trim_to(WARM_FLOOR)
        } else if crate::vram::trim_idle() {
            spare.trim_idle(now_ms())
        } else {
            Vec::new()
        }
    };
    trimmed(buffers);
}

pub(super) fn line() {
    let hits = HITS.swap(0, Ordering::Relaxed);
    let misses = MISSES.swap(0, Ordering::Relaxed);
    if enabled() && hits + misses > 0 {
        let kept = UAV_SPARE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .buffers
            .bytes;
        tracing::info!(
            hits,
            misses,
            spare_mib = kept >> 20,
            "device-local scratch UAV pool"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synchronous_retirement_requests_a_drain_on_either_side_of_completion() {
        let queue = Retirements::new();
        let entry = |value, fence, reuse| Retired {
            fence,
            buffers: vec![(value, MAX_ITEM + ALIGNMENT)],
            reuse,
        };
        // Fence completion can race with a recording relinquishing scratch.
        assert!(!queue.enqueue(entry(0, 4, Reuse::Scratch)));
        assert!(!queue.advance(3));
        assert!(queue.advance(4));
        // Synchronous recycling can queue rejects after note_completed ran.
        assert!(queue.enqueue(entry(1, 4, Reuse::Discard)));
        assert!(queue.enqueue(entry(2, 0, Reuse::Discard)));
        assert!(!queue.enqueue(entry(3, 5, Reuse::Batch)));
        let ready = take_completed(&mut queue.pending.lock().unwrap(), 4);
        assert_eq!(
            ready
                .into_iter()
                .map(|r| r.buffers[0].0)
                .collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert!(queue.advance(5));
    }

    #[test]
    fn fence_readiness_is_independent_of_retirement_order() {
        let entry = |fence| Retired {
            fence,
            buffers: vec![(fence, ALIGNMENT)],
            reuse: Reuse::Scratch,
        };
        let mut pending = vec![entry(9), entry(5), entry(0), entry(7)];
        let ready = take_completed(&mut pending, 5);
        assert_eq!(ready.iter().map(|r| r.fence).collect::<Vec<_>>(), [5, 0]);
        assert_eq!(pending.iter().map(|r| r.fence).collect::<Vec<_>>(), [9, 7]);
        assert!(take_completed(&mut pending, 6).is_empty());
        assert_eq!(take_completed(&mut pending, 9).len(), 2);
    }

    #[test]
    fn idle_trimming_uses_the_low_watermark_and_preserves_the_warm_floor() {
        let mut spare = UavSpare::new();
        for id in 1..=6 {
            assert_eq!(spare.buffers.give(id, 8 << 20, 256 << 20), None);
        }
        assert!(spare.trim_idle(10_000).is_empty());
        assert_eq!(spare.take(8 << 20), Some(6));
        assert_eq!(spare.buffers.give(7, 8 << 20, 256 << 20), None);
        let trimmed = spare.trim_idle(20_000);
        assert_eq!(
            trimmed.iter().map(|&(id, _)| id).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert_eq!(spare.buffers.bytes, WARM_FLOOR);
        assert_eq!(spare.trim_to(0).len(), 2);
        assert_eq!(spare.buffers.bytes, 0);
    }

    #[test]
    fn above_the_cache_cap_widths_are_aligned_without_overflow() {
        assert_eq!(bucket_size(MAX_ITEM + 1), Some(MAX_ITEM + ALIGNMENT));
        assert_eq!(bucket_size(0), Some(ALIGNMENT));
        assert_eq!(bucket_size(u64::MAX), None);
        let expected = if enabled() { 256 << 10 } else { 192 << 10 };
        assert_eq!(bucket_size(192 << 10), Some(expected));
    }
}
