//! The host's two command queues: graphics (`GRAPHICS`) and async compute
//! (`COMPUTE`).
//!
//! The title has one graphics queue (`kind == 0`) and four compute queues
//! (`kind == 2`), ordered against each other by the title's fences and
//! memory-value waits. Running the title's compute-queue submissions on a
//! second host `D3D12_COMMAND_LIST_TYPE_DIRECT` queue lets modern GPUs
//! (AMD RDNA / NVIDIA) overlap async compute work with graphics passes on
//! separate hardware rings while still accepting all direct command lists,
//! preludes, and legacy resource state transitions without invalid-state
//! failures.
//!
//! Cross-queue hazards (shared mutated textures, overlapping read/write
//! shadow-buffer ranges, CPU->GPU uploads, pipeline syncs, and present) are
//! ordered strictly via GPU-side `ID3D12CommandQueue::Wait` on the other
//! queue's fence (`Host::order`). Because every submission allocates its
//! fence value from a single monotonically increasing counter under the
//! submission lock and only ever waits on strictly smaller values already
//! queued on the other queue, the wait graph is guaranteed acyclic.
//!
//! Kill-switch: `VICTORY_ASYNC_COMPUTE_QUEUE=0` (or `VICTORY_ONE_QUEUE=1`)
//! sends every submission to the graphics queue.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D12::{D3D12_COMMAND_LIST_TYPE, D3D12_COMMAND_LIST_TYPE_DIRECT};

/// The host queue of the title's graphics queue, uploads, presents, and
/// synchronous submissions.
pub(crate) const GRAPHICS: usize = 0;
/// The host queue of the title's compute queues.
pub(crate) const COMPUTE: usize = 1;

/// Queue type of [`COMPUTE`]: a second direct queue accepts all direct lists,
/// preludes, and resource-state transitions while still scheduling in parallel
/// with [`GRAPHICS`] on hardware rings/ACEs.
#[cfg(windows)]
pub(crate) const COMPUTE_TYPE: D3D12_COMMAND_LIST_TYPE = D3D12_COMMAND_LIST_TYPE_DIRECT;

/// Whether the dedicated async compute queue is enabled (off by default:
/// a second direct queue yields ~0.0 overlap on WDDM while adding cross-queue
/// fence waits and `FlightTouch` overhead; opt-in via
/// `VICTORY_ASYNC_COMPUTE_QUEUE=1`).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_ASYNC_COMPUTE_QUEUE").is_some_and(|v| v == "1")
            && !std::env::var_os("VICTORY_ONE_QUEUE").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                enabled = on,
                "dedicated async compute host queue (VICTORY_ASYNC_COMPUTE_QUEUE=1)"
            );
        }
        on
    })
}

/// Maps a title queue kind (`D3D12_COMMAND_LIST_TYPE`: 2 = compute) to the
/// host queue index ([`GRAPHICS`] or [`COMPUTE`]).
pub(crate) fn for_kind(kind: u32) -> usize {
    if kind == 2 && enabled() { COMPUTE } else { GRAPHICS }
}

/// The other host queue index.
pub(crate) const fn other(queue: usize) -> usize {
    1 - queue
}

/// Reasons a host queue was ordered behind the other queue via GPU fence wait.
pub(crate) const WHY_SHARED: usize = 0;
pub(crate) const WHY_SEND: usize = 1;
pub(crate) const WHY_SETUP: usize = 2;
pub(crate) const WHY_PRESENT: usize = 3;
const WHYS: usize = 4;

/// Per-queue stats since the last report:
/// `[0]`: submissions sent, `[1]`: sent while the other queue had unwaited
/// in-flight work (overlapping), `[2..2+WHYS]`: GPU fence waits by reason.
static COUNTS: [[AtomicU64; 2 + WHYS]; 2] = [const { [const { AtomicU64::new(0) }; 2 + WHYS] }; 2];

pub(crate) fn sent(queue: usize, beside: bool) {
    COUNTS[queue][0].fetch_add(1, Relaxed);
    if beside {
        COUNTS[queue][1].fetch_add(1, Relaxed);
    }
}

pub(crate) fn waited(queue: usize, why: usize) {
    if let Some(slot) = COUNTS[queue].get(2 + why) {
        slot.fetch_add(1, Relaxed);
    }
}

/// Logs per-frame dual-queue submission & overlap metrics on the frame stats line.
pub(crate) fn line(frames: f64) {
    if !enabled() || frames <= 0.0 {
        return;
    }
    let c = COUNTS.each_ref().map(|q| q.each_ref().map(|n| n.swap(0, Relaxed) as f64 / frames));
    let (g, k) = (&c[GRAPHICS], &c[COMPUTE]);
    if g[0] + k[0] <= 0.0 {
        return;
    }
    tracing::info!(
        "host queues per frame (VICTORY_ASYNC_COMPUTE_QUEUE=1): graphics {:.1} sent ({:.1} overlapping compute, waits: shared {:.1}, send {:.1}, setup {:.1}, present {:.1}); compute {:.1} sent ({:.1} overlapping graphics, waits: shared {:.1}, send {:.1}, setup {:.1})",
        g[0],
        g[1],
        g[2 + WHY_SHARED],
        g[2 + WHY_SEND],
        g[2 + WHY_SETUP],
        g[2 + WHY_PRESENT],
        k[0],
        k[1],
        k[2 + WHY_SHARED],
        k[2 + WHY_SEND],
        k[2 + WHY_SETUP],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_mapping_and_other_index() {
        assert_eq!(other(GRAPHICS), COMPUTE);
        assert_eq!(other(COMPUTE), GRAPHICS);
        assert_eq!(for_kind(0), GRAPHICS);
        assert_eq!(for_kind(1), GRAPHICS);
        if enabled() {
            assert_eq!(for_kind(2), COMPUTE);
        } else {
            assert_eq!(for_kind(2), GRAPHICS);
        }
    }
}
