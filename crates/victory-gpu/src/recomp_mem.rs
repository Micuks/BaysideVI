//! Title-driven GPU resource memory classification fed by surgical
//! recompilation of `vic_AllocResourceMemoryFromHeap0or2` (`+0x2474690`) and
//! `vic_FreeResourceMemoryFromHeap0or2` (`+0x1086b0`).
//!
//! Each Heap 0 (cached) or Heap 2 (write-combined) resource allocation tells
//! `victory-gpu` its exact `(address, len, cpu_access, heap_bits)`:
//!
//! - `cpu_access == 0`: GPU-only (optional initial `memcpy` before first use;
//!   never CPU-written afterwards and never CPU-read).
//! - `cpu_access == 1`: CPU-write only (upload/dynamic; never CPU-read).
//! - `cpu_access == 2`: CPU-read (readback ring / readback accessor).
//! - `cpu_access == 3`: CPU-read + CPU-write (e.g., water simulation textures).
//!
//! Unregistered memory (any allocation that bypassed `Heap0or2`) is treated
//! conservatively and keeps full tracking/readback.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use std::sync::{Mutex, RwLock};

/// Active readback classification mode:
/// - `0`: off (pass-through)
/// - `1`: conservative GPU-only (`cpu_access == 0`, 4 KiB-isolated or dedicated buffer)
///   + texture readback filter (`(cpu_access & 2) == 0`)
/// - `2`: aggressive (`(cpu_access & 2) == 0` for all buffers and textures)
static MODE: AtomicU8 = AtomicU8::new(0);
static ANY: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU64 = AtomicU64::new(1);

/// Stamp for recorded write filters. Replacing or removing an allocation
/// invalidates any filter that previously covered it.
#[inline]
pub(crate) fn classification_generation() -> u64 {
    GENERATION.load(Acquire)
}

/// Per-1-MiB VA bucket generation counters (`bucket = (addr >> 20) & 255`).
/// Unrelated `on_free` / `on_alloc` churn only bumps the 1–2 buckets touched by
/// that allocation instead of invalidating every `Shadow` and TLS cache globally.
const BUCKETS: usize = 256;
const BUCKET_SHIFT: u32 = 20;
static BUCKET_GEN: [AtomicU64; BUCKETS] = [const { AtomicU64::new(1) }; BUCKETS];
/// Per-1-MiB VA bucket count of live page-isolated `cpu_access == 0` allocations
/// whose `synced == true`. Lets `is_gpu_only_range_synced` fast-return `false`
/// in one relaxed load for buckets with no synced sub-allocations.
static SYNCED_IN_BUCKET: [AtomicU32; BUCKETS] = [const { AtomicU32::new(0) }; BUCKETS];

#[inline(always)]
fn bucket_of(addr: u64) -> usize {
    ((addr >> BUCKET_SHIFT) as usize) & (BUCKETS - 1)
}

/// Calls `f` once for every unique bucket index covered by `[start, end)`.
#[inline]
fn for_each_bucket(start: u64, end: u64, mut f: impl FnMut(usize)) {
    if start >= end {
        return;
    }
    let first = start >> BUCKET_SHIFT;
    let last = (end - 1) >> BUCKET_SHIFT;
    let count = (last - first + 1).min(BUCKETS as u64);
    for k in 0..count {
        f(((first + k) as usize) & (BUCKETS - 1));
    }
}

#[inline]
fn bump_buckets(start: u64, end: u64) {
    for_each_bucket(start, end, |b| {
        BUCKET_GEN[b].fetch_add(1, Release);
    });
}

#[inline]
fn adjust_synced_buckets(start: u64, end: u64, add: bool) {
    for_each_bucket(start, end, |b| {
        if add {
            SYNCED_IN_BUCKET[b].fetch_add(1, Release);
        } else {
            SYNCED_IN_BUCKET[b].fetch_sub(1, Release);
        }
    });
}

/// Returns a monotonic generation token covering all 1 MiB buckets of
/// `[start, start + len)` (up to 8 MiB), or `None` if wider than 8 buckets.
/// Since each bucket counter only ever increases, their wrapping sum strictly
/// changes whenever any touched bucket changes.
#[inline(always)]
pub(crate) fn range_bucket_gen(start: u64, len: u64) -> Option<u64> {
    if len == 0 {
        return None;
    }
    let end = start.checked_add(len)?;
    let b0 = start >> BUCKET_SHIFT;
    let b1 = (end - 1) >> BUCKET_SHIFT;
    let count = b1 - b0 + 1;
    if count == 1 {
        return Some(BUCKET_GEN[(b0 as usize) & (BUCKETS - 1)].load(Acquire));
    }
    if count > 8 {
        return None;
    }
    let mut sum = 0u64;
    for k in 0..count {
        sum = sum.wrapping_add(BUCKET_GEN[((b0 + k) as usize) & (BUCKETS - 1)].load(Acquire));
    }
    Some(sum)
}

/// One live title allocation in Heap 0 or Heap 2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AllocEntry {
    start: u64,
    end: u64,
    cpu_access: u8,
    heap_bits: u8,
    /// True once a `Shadow::update` has synced the full `[start, end)` of this
    /// `cpu_access == 0` allocation (reset on `invalidate_synced` / `on_alloc`
    /// / `on_free`). Enables sub-range refresh skipping even inside large
    /// multi-allocation Heap 0/2 buffers and windows.
    synced: bool,
    /// The registration serial ([`tenant`]).
    serial: u64,
}

/// The last [`AllocEntry::serial`] given.
static SERIAL: AtomicU64 = AtomicU64::new(0);

impl AllocEntry {
    #[inline(always)]
    fn page_isolated(self) -> bool {
        (self.start & 0xfff) == 0 && (self.end & 0xfff) == 0
    }

    #[inline(always)]
    fn isolated_gpu_only(self, dedicated_buf: bool, buf_start: u64, buf_len: u64) -> bool {
        self.cpu_access == 0
            && (self.page_isolated()
                || (dedicated_buf
                    && self.start <= buf_start
                    && buf_start.checked_add(buf_len).is_some_and(|e| self.end >= e)))
    }

    #[inline(always)]
    fn eligible_no_readback(self, mode: u8, level: u8, dedicated_buf: bool, buf_start: u64, buf_len: u64) -> bool {
        if level == 0 || self.cpu_access >= 2 || (level == 1 && self.cpu_access != 0) {
            return false;
        }
        match mode {
            1 => self.isolated_gpu_only(dedicated_buf, buf_start, buf_len),
            2 => true,
            _ => false,
        }
    }
}

static ALLOCS: RwLock<BTreeMap<u64, AllocEntry>> = RwLock::new(BTreeMap::new());

/// Live allocation counts and bytes by `cpu_access` (`0..4`).
static LIVE_COUNT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static LIVE_BYTES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Per-5s delta counters (swapped to 0 on log):
/// - `[0]`: buffer `gpu_writes` fully skipped (calls)
/// - `[1]`: buffer `gpu_writes` skipped bytes
/// - `[2]`: buffer `gpu_writes` kept (calls)
/// - `[3]`: buffer `gpu_writes` kept because `cpu_access & 2 != 0` (calls)
/// - `[4]`: buffer `gpu_writes` kept because unaligned/cpu_write in mode 1 (calls)
/// - `[5]`: buffer `gpu_writes` partial sub-range splits (calls)
/// - `[6]`: dedicated `cpu_access == 0` post-init `Shadow::update` skipped (calls)
/// - `[7]`: `texback::wanted` skipped (explicit `cpu_access & 2 == 0`)
/// - `[8]`: `texback::wanted` kept (`cpu_access & 2 != 0`)
/// - `[9]`: `texback::wanted` kept (unregistered)
/// - `[10]`: `picked::declare` shadows skipped
/// - `[11]`: sub-range `cpu_access == 0` post-init refreshes skipped
static PERIOD: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

/// Periodic 5-second log callbacks registered by `apps/victory` (e.g.
/// `victory_loader::recomp::log_periodic`).
static PERIODIC_LOGS: Mutex<Vec<fn(f64)>> = Mutex::new(Vec::new());

/// Sets the active classification mode (`0` = off, `1` = conservative, `2` = aggressive).
pub fn set_mode(mode: u8) {
    MODE.store(mode.min(2), Release);
    GENERATION.fetch_add(1, Release);
    for b in &BUCKET_GEN {
        b.fetch_add(1, Release);
    }
}

/// Returns the active classification mode.
#[inline(always)]
pub fn mode() -> u8 {
    MODE.load(Relaxed)
}

/// Registers a callback invoked every 5 seconds on `victory-gpu`'s meter thread
/// with the number of frames elapsed in that window.
pub fn register_periodic_log(cb: fn(f64)) {
    PERIODIC_LOGS.lock().unwrap_or_else(|e| e.into_inner()).push(cb);
}

// ---------------------------------------------------------------------------
// Thread-local 8-slot direct cache (zero locks on hot gpu_writes/update paths).

#[derive(Clone, Copy)]
struct Cached {
    start: u64,
    end: u64,
    cpu_access: u8,
    heap_bits: u8,
    synced: bool,
    serial: u64,
    valid: bool,
}

impl Cached {
    const EMPTY: Self = Self { start: 0, end: 0, cpu_access: 0, heap_bits: 0, synced: false, serial: 0, valid: false };
}

#[derive(Clone, Copy)]
struct LocalCache {
    epoch: u64,
    next: usize,
    entries: [Cached; 8],
}

impl LocalCache {
    const EMPTY: Self = Self { epoch: 0, next: 0, entries: [Cached::EMPTY; 8] };
}

thread_local! {
    static CACHE: Cell<LocalCache> = const { Cell::new(LocalCache::EMPTY) };
}

#[inline(always)]
fn cache_lookup(addr: u64, end: u64, epoch: u64) -> Option<AllocEntry> {
    CACHE
        .try_with(|cell| {
            let c = cell.get();
            if c.epoch != epoch {
                return None;
            }
            for e in c.entries {
                if e.valid && e.start <= addr && end <= e.end {
                    return Some(AllocEntry {
                        start: e.start,
                        end: e.end,
                        cpu_access: e.cpu_access,
                        heap_bits: e.heap_bits,
                        synced: e.synced,
                        serial: e.serial,
                    });
                }
            }
            None
        })
        .ok()
        .flatten()
}

#[inline(always)]
fn cache_insert(entry: AllocEntry, epoch: u64) {
    let _ = CACHE.try_with(|cell| {
        let mut c = cell.get();
        if c.epoch != epoch {
            c = LocalCache { epoch, next: 0, entries: [Cached::EMPTY; 8] };
        }
        let slot = c.next & 7;
        c.entries[slot] = Cached {
            start: entry.start,
            end: entry.end,
            cpu_access: entry.cpu_access,
            heap_bits: entry.heap_bits,
            synced: entry.synced,
            serial: entry.serial,
            valid: true,
        };
        c.next = (slot + 1) & 7;
        cell.set(c);
    });
}

// ---------------------------------------------------------------------------
// Allocation / free registration callbacks (called from recomp/mem.rs).

/// Records a Heap 0/2 resource allocation `[addr, addr + len)` with its title
/// `cpu_access` (`0..=3`) and `heap_bits`.
///
/// Self-healing: removes any stale overlapping ranges first (in case an
/// allocation was reclaimed outside `vic_FreeResourceMemoryFromHeap0or2`).
pub extern "system" fn on_alloc(addr: u64, len: u64, cpu_access: u8, heap_bits: u8) {
    if addr == 0 || len == 0 {
        return;
    }
    let Some(end) = addr.checked_add(len) else {
        return;
    };
    crate::finals::written(addr as usize, len as usize);
    let access = cpu_access & 3;
    let serial = loop {
        let serial = SERIAL.fetch_add(1, Relaxed).wrapping_add(1);
        if serial != 0 {
            break serial;
        }
    };
    let entry = AllocEntry { start: addr, end, cpu_access: access, heap_bits, synced: false, serial };

    let mut map = ALLOCS.write().unwrap_or_else(|e| e.into_inner());

    // Remove any entry whose start < end and whose end > addr.
    let mut stale = Vec::new();
    if let Some((&prev_k, &prev_v)) = map.range(..addr).next_back()
        && prev_v.end > addr
    {
        stale.push(prev_k);
    }
    for (&k, _) in map.range(addr..end) {
        stale.push(k);
    }
    // A bucket generation must never publish ahead of TLS invalidation.
    if !stale.is_empty() {
        GENERATION.fetch_add(1, Release);
    }
    for k in stale {
        if let Some(old) = map.remove(&k) {
            let idx = (old.cpu_access & 3) as usize;
            LIVE_COUNT[idx].fetch_sub(1, Relaxed);
            LIVE_BYTES[idx].fetch_sub(old.end - old.start, Relaxed);
            if old.synced {
                adjust_synced_buckets(old.start, old.end, false);
            }
            bump_buckets(old.start, old.end);
        }
    }

    map.insert(addr, entry);
    LIVE_COUNT[access as usize].fetch_add(1, Relaxed);
    LIVE_BYTES[access as usize].fetch_add(len, Relaxed);
    bump_buckets(addr, end);
    ANY.store(true, Release);
}

/// Removes a Heap 0/2 resource allocation starting at `addr` and invalidates
/// thread-local lookup caches.
pub extern "system" fn on_free(addr: u64) {
    if addr == 0 || !ANY.load(Acquire) {
        return;
    }
    let removed = {
        let mut map = ALLOCS.write().unwrap_or_else(|e| e.into_inner());
        let old = map.remove(&addr);
        if let Some(old) = old {
            let idx = (old.cpu_access & 3) as usize;
            LIVE_COUNT[idx].fetch_sub(1, Relaxed);
            LIVE_BYTES[idx].fetch_sub(old.end - old.start, Relaxed);
            if old.synced {
                adjust_synced_buckets(old.start, old.end, false);
            }
            GENERATION.fetch_add(1, Release);
            bump_buckets(old.start, old.end);
        }
        old
    };
    if let Some(old) = removed {
        crate::finals::written(old.start as usize, (old.end - old.start) as usize);
    }
}

// ---------------------------------------------------------------------------
// Queries used by `shadow.rs`, `texback.rs`, and `picked.rs`.

/// Result of classifying a shader UAV write `[address, address + len)`.
/// `cpu_written` flags filtered ranges that need store preservation because
/// CPU writes to the allocation or a neighbor can trigger a refresh.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WriteFilter {
    /// Skip `defer_gpu_write` for this entire range.
    SkipAll { cpu_written: bool },
    /// Keep the entire `[address, address + len)` write as before.
    KeepWhole,
    /// Wide mixed UAV write: emit `defer_gpu_write` only for these sub-ranges
    /// `(start, end)` that still need readback.
    /// `cpu_written` describes only the ranges excluded from readback.
    KeepSubranges { ranges: Vec<(usize, usize)>, cpu_written: bool },
}

/// Classifies a shader UAV write `[address, address + len)` on a `Shadow`
/// covering `[buf_start, buf_start + buf_len)`.
pub(crate) fn filter_gpu_write(
    address: u64,
    len: u64,
    dedicated_buf: bool,
    buf_start: u64,
    buf_len: u64,
    level: u8,
) -> WriteFilter {
    let m = MODE.load(Relaxed);
    if m == 0 || len == 0 || !ANY.load(Acquire) || level == 0 {
        return WriteFilter::KeepWhole;
    }
    let Some(end) = address.checked_add(len) else {
        return WriteFilter::KeepWhole;
    };

    // Fast path: thread-local 8-slot cache.
    let epoch = classification_generation();
    if let Some(entry) = cache_lookup(address, end, epoch) {
        return classify_single(entry, m, level, dedicated_buf, buf_start, buf_len, len);
    }

    let map = ALLOCS.read().unwrap_or_else(|e| e.into_inner());

    // Check if a single entry covers the whole [address, end).
    if let Some((_, &entry)) = map.range(..=address).next_back()
        && entry.end >= end
    {
        drop(map);
        cache_insert(entry, epoch);
        return classify_single(entry, m, level, dedicated_buf, buf_start, buf_len, len);
    }

    // Otherwise check all overlapping entries in [address, end) and subtract
    // only eligible no-readback intervals (preserving any CpuReadback or
    // unregistered gaps).
    let mut keep: Vec<(usize, usize)> = Vec::new();
    let mut cursor = address;
    let mut skipped_bytes = 0u64;
    let mut cpu_written = false;

    // Candidate overlapping from before `address`.
    let first_start = map
        .range(..address)
        .next_back()
        .filter(|(_, v)| v.end > address)
        .map_or(address, |(&k, _)| k);

    for (_, &entry) in map.range(first_start..end) {
        if entry.end <= cursor {
            continue;
        }
        if entry.start >= end {
            break;
        }
        if entry.eligible_no_readback(m, level, dedicated_buf, buf_start, buf_len) {
            cpu_written |= !entry.isolated_gpu_only(dedicated_buf, buf_start, buf_len);
            let cut_lo = entry.start.max(cursor);
            let cut_hi = entry.end.min(end);
            if cut_lo > cursor {
                keep.push((cursor as usize, cut_lo as usize));
            }
            skipped_bytes += cut_hi - cut_lo;
            cursor = cut_hi;
        }
    }
    drop(map);

    if skipped_bytes == 0 {
        PERIOD[2].fetch_add(1, Relaxed);
        return WriteFilter::KeepWhole;
    }
    if cursor < end {
        keep.push((cursor as usize, end as usize));
    }
    if keep.is_empty() {
        PERIOD[0].fetch_add(1, Relaxed);
        PERIOD[1].fetch_add(len, Relaxed);
        WriteFilter::SkipAll { cpu_written }
    } else {
        PERIOD[5].fetch_add(1, Relaxed);
        PERIOD[1].fetch_add(skipped_bytes, Relaxed);
        WriteFilter::KeepSubranges { ranges: keep, cpu_written }
    }
}

#[inline(always)]
fn classify_single(
    entry: AllocEntry,
    mode: u8,
    level: u8,
    dedicated_buf: bool,
    buf_start: u64,
    buf_len: u64,
    len: u64,
) -> WriteFilter {
    if entry.eligible_no_readback(mode, level, dedicated_buf, buf_start, buf_len) {
        PERIOD[0].fetch_add(1, Relaxed);
        PERIOD[1].fetch_add(len, Relaxed);
        WriteFilter::SkipAll { cpu_written: !entry.isolated_gpu_only(dedicated_buf, buf_start, buf_len) }
    } else {
        PERIOD[2].fetch_add(1, Relaxed);
        if (entry.cpu_access & 2) != 0 {
            PERIOD[3].fetch_add(1, Relaxed);
        } else {
            PERIOD[4].fetch_add(1, Relaxed);
        }
        WriteFilter::KeepWhole
    }
}

/// Whether a copy whose refreshes are skipped is taken again once the title
/// has freed its memory and given the same addresses out anew
/// (`VICTORY_RECOMP_TENANT`, on; `0`: never again, as before).
///
/// The skip was decided by "the copy was taken whole once" and "its range
/// lies in an allocation the title marked GPU-only". The first stayed true
/// for the copy's life and the second is true again as soon as the next
/// allocation there is of that kind, so the card went on reading the bytes
/// of the allocation before (runs play-20261206-114022 and -114212, in a
/// build that compared the copies whose refresh was skipped with title
/// memory: 18 copies in three minutes, index lists among them).
pub(crate) fn tenant_fix() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RECOMP_TENANT").is_none_or(|v| v != "0"))
}

/// The registration that contains the whole range.
#[derive(Clone, Copy)]
pub(crate) struct Tenant {
    pub(crate) serial: u64,
    pub(crate) cpu_access: u8,
}

pub(crate) fn tenant(start: u64, len: u64) -> Option<Tenant> {
    if MODE.load(Relaxed) == 0 || len == 0 || !ANY.load(Acquire) {
        return None;
    }
    let end = start.checked_add(len)?;
    let entry = lookup_whole(start, end)?;
    Some(Tenant { serial: entry.serial, cpu_access: entry.cpu_access })
}

fn lookup_whole(start: u64, end: u64) -> Option<AllocEntry> {
    let epoch = GENERATION.load(Acquire);
    if let Some(entry) = cache_lookup(start, end, epoch) {
        return Some(entry);
    }
    let map = ALLOCS.read().unwrap_or_else(|e| e.into_inner());
    let (_, &entry) = map.range(..=start).next_back().filter(|(_, e)| e.end >= end)?;
    drop(map);
    cache_insert(entry, epoch);
    Some(entry)
}

/// Whether a copy shaders write in undeclared writes (those this module
/// filters) takes from title memory only the words the title changed
/// (`VICTORY_RECOMP_KEEP_STORES`, on; `0`: keep CPU-writable stores
/// declared), where the title's CPU writes the allocation too.
///
/// An undeclared write is never copied back, so title memory keeps its old
/// bytes where the shaders stored; a refresh that takes a written page whole
/// puts those old bytes over the shaders' (run play-20261206-114022,
/// compared the same way: 180 such refreshes a second in a dozen buffers,
/// with surfaces white for single frames; no flashes in runs -121443 and
/// -122749, with those writes declared again and with this). Declaring
/// them ([`write_filter`] at 1) costs a snapshot, a comparison and a copy
/// back of each buffer every frame; taking only the changed words costs a
/// comparison of the pages the title wrote.
pub(crate) fn keep_stores() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RECOMP_KEEP_STORES").is_none_or(|v| v != "0"))
}

/// Since the last line: copies that began to take changed words only, the
/// bytes of the references made for those in the PC's memory, pages taken
/// that way, bytes compared, bytes that went into the copies; since the
/// start: copies, reference bytes.
pub(crate) static KEEP: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Since the last line: copies taken again because their allocation was
/// registered anew, and their bytes; since the start: copies.
pub(crate) static TENANT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Which shader writes are left undeclared (`VICTORY_RECOMP_WRITE_FILTER`):
/// `2` or unset: also filter eligible CPU-write-only shadows that can
/// preserve stores; `1`: only allocations the title marked GPU-only
/// (`cpu_access == 0`); `0`: none.
///
/// An undeclared write holds no refresh off its range and is never copied
/// back into title memory. Where refreshes of the range still run (an
/// allocation the title's CPU writes, `cpu_access == 1`), they put title
/// memory's bytes over what the shaders stored ([`keep_stores`], which is
/// the answer by default; `1` here is the exact one).
pub(crate) fn write_filter() -> u8 {
    static LEVEL: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| match std::env::var("VICTORY_RECOMP_WRITE_FILTER").as_deref().map(str::trim) {
        Ok("0") => 0,
        Ok("1") => 1,
        _ => 2,
    })
}

/// Counts one skipped post-init refresh on a dedicated GPU-only buffer.
#[inline(always)]
pub(crate) fn note_refresh_skipped() {
    PERIOD[6].fetch_add(1, Relaxed);
}

/// Whether `[start, start + len)` lies wholly inside a 4 KiB-isolated
/// `cpu_access == 0` (GPU-only) Heap 0/2 allocation that has already completed
/// a full initial `Shadow::update` (`synced == true`). When supplied,
/// `serial` must match the registration that this shadow uploaded.
///
/// Works for sub-allocations inside large multi-buffer Heap 0/2 slabs and
/// windows (not only single-buffer dedicated shadows).
pub(crate) fn is_gpu_only_range_synced(start: u64, len: u64, serial: Option<u64>) -> bool {
    if MODE.load(Relaxed) == 0 || len == 0 || !ANY.load(Acquire) {
        return false;
    }
    // Single relaxed load fast-rejects 98%+ of ranges whose 1 MiB VA bucket has
    // zero synced page-isolated GPU-only sub-allocations.
    if SYNCED_IN_BUCKET[bucket_of(start)].load(Relaxed) == 0 {
        return false;
    }
    let Some(end) = start.checked_add(len) else {
        return false;
    };
    if let Some(entry) = lookup_whole(start, end)
        && entry.cpu_access == 0
        && entry.synced
        && entry.page_isolated()
        && serial.is_none_or(|serial| entry.serial == serial)
    {
        PERIOD[11].fetch_add(1, Relaxed);
        return true;
    }
    false
}

/// Marks any 4 KiB-isolated `cpu_access == 0` allocations wholly contained in
/// `[from, to)` as initially synced after `Shadow::update` finishes. If
/// supplied, `serial` is the registration captured before the upload.
///
/// Takes only a read lock on the common steady-state path when nothing in
/// `[from, to)` needs transitioning from `synced = false` to `true`.
pub(crate) fn mark_gpu_only_synced(from: u64, to: u64, serial: Option<u64>) {
    if MODE.load(Relaxed) == 0 || from >= to || !ANY.load(Acquire) {
        return;
    }
    let needs_sync = |e: &AllocEntry| {
        e.end <= to && e.cpu_access == 0 && !e.synced && e.page_isolated() && serial.is_none_or(|serial| e.serial == serial)
    };
    let any_unsynced = {
        let map = ALLOCS.read().unwrap_or_else(|e| e.into_inner());
        map.range(from..to).any(|(_, e)| needs_sync(e))
    };
    if !any_unsynced {
        return;
    }
    let mut map = ALLOCS.write().unwrap_or_else(|e| e.into_inner());
    let mut changed = false;
    for (_, e) in map.range_mut(from..to) {
        if needs_sync(e) {
            if !changed {
                GENERATION.fetch_add(1, Release);
                changed = true;
            }
            e.synced = true;
            adjust_synced_buckets(e.start, e.end, true);
            bump_buckets(e.start, e.end);
        }
    }
}

/// Clears `synced` on any registered allocation overlapping `[addr, addr + len)`
/// whenever host/kernel code writes title memory (`Step::Copy`,
/// `watch::title_memory_written`), guaranteeing subsequent refreshes always
/// pick up newly streamed or copied data.
pub(crate) fn invalidate_synced(addr: u64, len: u64) {
    if len == 0 || !ANY.load(Acquire) {
        return;
    }
    let Some(end) = addr.checked_add(len) else {
        return;
    };
    // Fast-reject if none of the touched 1 MiB buckets hold any synced entry.
    let mut any_bucket = false;
    for_each_bucket(addr, end, |b| {
        if SYNCED_IN_BUCKET[b].load(Relaxed) != 0 {
            any_bucket = true;
        }
    });
    if !any_bucket {
        return;
    }
    let any_synced = {
        let map = ALLOCS.read().unwrap_or_else(|e| e.into_inner());
        let prev_hit = map
            .range(..addr)
            .next_back()
            .is_some_and(|(_, e)| e.end > addr && e.synced);
        prev_hit || map.range(addr..end).any(|(_, e)| e.synced)
    };
    if !any_synced {
        return;
    }
    let mut map = ALLOCS.write().unwrap_or_else(|e| e.into_inner());
    GENERATION.fetch_add(1, Release);
    if let Some((_, prev)) = map.range_mut(..addr).next_back()
        && prev.end > addr
        && prev.synced
    {
        prev.synced = false;
        adjust_synced_buckets(prev.start, prev.end, false);
        bump_buckets(prev.start, prev.end);
    }
    for (_, e) in map.range_mut(addr..end) {
        if e.synced {
            e.synced = false;
            adjust_synced_buckets(e.start, e.end, false);
            bump_buckets(e.start, e.end);
        }
    }
}

/// Whether `picked::declare` can safely skip declaring `Shadow` covering
/// `[start, start + len)`.
pub(crate) fn skip_picked(start: u64, len: u64, dedicated_buf: bool) -> bool {
    skip_picked_at_level(start, len, dedicated_buf, write_filter())
}

fn skip_picked_at_level(start: u64, len: u64, dedicated_buf: bool, level: u8) -> bool {
    if MODE.load(Relaxed) == 0 || level == 0 || len == 0 || !ANY.load(Acquire) {
        return false;
    }
    let Some(end) = start.checked_add(len) else {
        return false;
    };
    let map = ALLOCS.read().unwrap_or_else(|e| e.into_inner());
    let hit = map.range(..=start).next_back().and_then(|(_, &e)| (e.end >= end).then_some(e));
    drop(map);
    // Picked writes never establish a baseline to preserve stores on refresh.
    if let Some(entry) = hit
        && entry.isolated_gpu_only(dedicated_buf, start, len)
    {
        PERIOD[10].fetch_add(1, Relaxed);
        return true;
    }
    false
}

/// Whether `texback::wanted` should skip texture readback for a texture placed
/// at title virtual address `addr`.
///
/// Conservative: returns `true` ONLY if `addr` lies inside a registered Heap 0/2
/// allocation with `(cpu_access & 2) == 0`. Water sim textures (`cpu_access=3`),
/// 64x64 readback accessors (`cpu_access=2`), and unregistered textures return
/// `false` (keep readback).
pub(crate) fn skip_texture_readback(addr: u64) -> bool {
    if MODE.load(Relaxed) == 0 || addr == 0 || !ANY.load(Acquire) {
        return false;
    }
    let epoch = GENERATION.load(Acquire);
    let hit = if let Some(entry) = cache_lookup(addr, addr.saturating_add(1), epoch) {
        Some(entry)
    } else {
        let map = ALLOCS.read().unwrap_or_else(|e| e.into_inner());
        let found = map.range(..=addr).next_back().and_then(|(_, &e)| (e.end > addr).then_some(e));
        drop(map);
        if let Some(e) = found {
            cache_insert(e, epoch);
        }
        found
    };
    match hit {
        Some(e) if (e.cpu_access & 2) == 0 => {
            PERIOD[7].fetch_add(1, Relaxed);
            true
        }
        Some(_) => {
            PERIOD[8].fetch_add(1, Relaxed);
            false
        }
        None => {
            PERIOD[9].fetch_add(1, Relaxed);
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Periodic 5-second telemetry (invoked from `host.rs` `Meter::frame`).

pub(crate) fn log_five_seconds(frames: f64) {
    let cbs: Vec<fn(f64)> = PERIODIC_LOGS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for cb in cbs {
        cb(frames);
    }

    let m = MODE.load(Relaxed);
    if m == 0 || !ANY.load(Acquire) {
        return;
    }
    let t = [TENANT[0].swap(0, Relaxed), TENANT[1].swap(0, Relaxed), TENANT[2].load(Relaxed)];
    if t[0] != 0 {
        tracing::info!(
            "surgical recomp [mem]: {} copies taken again in the last 5 s as their allocation was registered anew ({} KB; VICTORY_RECOMP_TENANT={}), {} since the start; shader writes left undeclared: VICTORY_RECOMP_WRITE_FILTER={}",
            t[0],
            t[1] >> 10,
            u8::from(tenant_fix()),
            t[2],
            write_filter()
        );
    }
    let k: [u64; 5] = std::array::from_fn(|i| KEEP[i].swap(0, Relaxed));
    if k.iter().any(|&v| v != 0) {
        tracing::info!(
            "surgical recomp [mem]: copies shaders write undeclared in allocations the CPU writes take changed words only (VICTORY_RECOMP_KEEP_STORES={}): {} more in the last 5 s ({} KB of references), {:.1} MB compared and {:.2} MB taken in {} looks; since the start {} copies, {} KB of references",
            u8::from(keep_stores()),
            k[0],
            k[1] >> 10,
            k[3] as f64 / (1 << 20) as f64,
            k[4] as f64 / (1 << 20) as f64,
            k[2],
            KEEP[5].load(Relaxed),
            KEEP[6].load(Relaxed) >> 10,
        );
    }
    let p: [u64; 12] = std::array::from_fn(|i| PERIOD[i].swap(0, Relaxed));
    let f = frames.max(1.0);
    let lc: [u64; 4] = std::array::from_fn(|i| LIVE_COUNT[i].load(Relaxed));
    let lb: [u64; 4] = std::array::from_fn(|i| LIVE_BYTES[i].load(Relaxed) >> 20);
    tracing::info!(
        "surgical recomp [readback={m}] per frame: gpu_writes skipped {:.0} ({:.2} MB) / split {:.0} / kept {:.0} (cpu_read {:.0}, unaligned/write {:.0}), post-init refreshes skipped {:.0} (+{:.0} subrange), picked skipped {:.0}, texback skipped {:.0} / kept {:.0} (+{:.0} unknown); live heap0/2 allocs by cpu_access [gpu_only={} ({} MB), write={} ({} MB), read={} ({} MB), rw={} ({} MB)]",
        p[0] as f64 / f,
        p[1] as f64 / (1 << 20) as f64 / f,
        p[5] as f64 / f,
        p[2] as f64 / f,
        p[3] as f64 / f,
        p[4] as f64 / f,
        p[6] as f64 / f,
        p[11] as f64 / f,
        p[10] as f64 / f,
        p[7] as f64 / f,
        p[8] as f64 / f,
        p[9] as f64 / f,
        lc[0], lb[0],
        lc[1], lb[1],
        lc[2], lb[2],
        lc[3], lb[3],
    );
}

#[cfg(test)]
#[allow(clippy::unusual_byte_groupings)]
pub(crate) mod tests {
    use super::*;

    pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

    pub(crate) fn reset(mode: u8) {
        ALLOCS.write().unwrap().clear();
        for i in 0..4 {
            LIVE_COUNT[i].store(0, Relaxed);
            LIVE_BYTES[i].store(0, Relaxed);
        }
        for b in &SYNCED_IN_BUCKET {
            b.store(0, Relaxed);
        }
        ANY.store(false, Release);
        set_mode(mode);
    }

    #[test]
    fn mode1_skips_gpu_only_page_isolated_and_dedicated_but_keeps_cpu_readback() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(1);

        // 1. Page-isolated GPU-only buffer (cpu_access=0, 4 KiB aligned).
        on_alloc(0xd8000_0000, 0x28000, 0, 1);
        // 2. Unaligned GPU-only buffer (cpu_access=0, not 4 KiB aligned).
        on_alloc(0xd8010_0100, 0x800, 0, 1);
        // 3. CPU-write-only buffer (cpu_access=1, 4 KiB aligned).
        on_alloc(0xd8020_0000, 0x10000, 1, 1);
        // 4. CPU-readback ring buffer in Heap 2 WC (cpu_access=2).
        on_alloc(0xd8030_0000, 0x4000, 2, 1);
        // 5. Water sim texture (cpu_access=3).
        on_alloc(0xd8040_0000, 0x40000, 3, 1);

        // Page-isolated GPU-only skipped even inside a LOOSE window.
        assert_eq!(filter_gpu_write(0xd8000_0000, 0x28000, false, 0xd8000_0000, 0x400000, 2), WriteFilter::SkipAll { cpu_written: false });
        // Unaligned GPU-only: kept in a LOOSE window, skipped for a dedicated buffer.
        assert_eq!(filter_gpu_write(0xd8010_0100, 0x800, false, 0xd8000_0000, 0x400000, 2), WriteFilter::KeepWhole);
        assert_eq!(filter_gpu_write(0xd8010_0100, 0x800, true, 0xd8010_0100, 0x800, 2), WriteFilter::SkipAll { cpu_written: false });
        // CPU-write-only kept in Mode 1.
        assert_eq!(filter_gpu_write(0xd8020_0000, 0x10000, true, 0xd8020_0000, 0x10000, 2), WriteFilter::KeepWhole);
        // CPU-readback ALWAYS kept.
        assert_eq!(filter_gpu_write(0xd8030_0000, 0x4000, true, 0xd8030_0000, 0x4000, 2), WriteFilter::KeepWhole);
        // Unregistered ALWAYS kept.
        assert_eq!(filter_gpu_write(0xd9999_0000, 0x4000, true, 0xd9999_0000, 0x4000, 2), WriteFilter::KeepWhole);

        // Texture readback filter: skips cpu_access 0 & 1, keeps 2, 3, and unknown.
        assert!(skip_texture_readback(0xd8000_0000));
        assert!(skip_texture_readback(0xd8020_0000));
        assert!(!skip_texture_readback(0xd8030_0000));
        assert!(!skip_texture_readback(0xd8040_0000));
        assert!(!skip_texture_readback(0xd9999_0000));

        // Free invalidates cache immediately so re-use is never misclassified.
        on_free(0xd8000_0000);
        assert_eq!(filter_gpu_write(0xd8000_0000, 0x28000, false, 0xd8000_0000, 0x400000, 2), WriteFilter::KeepWhole);
        assert!(!skip_texture_readback(0xd8000_0000));
    }

    #[test]
    fn wide_mixed_uav_subtracts_only_gpu_only_and_preserves_cpu_readback() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(1);

        // Layout inside [0xd5000_0000 .. 0xd5004_0000):
        //   [0x0000..0x1000): GPU-only (skip)
        //   [0x1000..0x2000): CPU-readback (KEEP!)
        //   [0x2000..0x3000): GPU-only (skip)
        //   [0x3000..0x4000): unregistered (KEEP!)
        on_alloc(0xd5000_0000, 0x1000, 0, 1);
        on_alloc(0xd5000_1000, 0x1000, 2, 1);
        on_alloc(0xd5000_2000, 0x1000, 0, 1);

        assert_eq!(
            filter_gpu_write(0xd5000_0000, 0x4000, false, 0xd5000_0000, 0x400000, 2),
            WriteFilter::KeepSubranges {
                ranges: vec![(0xd5000_1000, 0xd5000_2000), (0xd5000_3000, 0xd5000_4000)],
                cpu_written: false,
            }
        );
    }

    #[test]
    fn an_address_given_out_again_is_another_tenant() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);

        on_alloc(0xd7000_0000, 0x1000, 0, 1);
        let first = tenant(0xd7000_0000, 0x1000).expect("an allocation holds it").serial;
        assert_eq!(tenant(0xd7000_0000, 0x800).map(|t| t.serial), Some(first));

        // Freed: nothing there. Given out again: another tenant.
        on_free(0xd7000_0000);
        assert!(tenant(0xd7000_0000, 0x1000).is_none());
        on_alloc(0xd7000_0000, 0x1000, 0, 1);
        let second = tenant(0xd7000_0000, 0x1000).expect("an allocation holds it again").serial;
        assert_ne!(first, second);
    }

    #[test]
    fn tenant_serials_skip_zero_on_wrap() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);
        let saved = SERIAL.swap(u64::MAX - 1, Relaxed);
        on_alloc(0xd7000_0000, 0x1000, 0, 1);
        on_alloc(0xd7000_1000, 0x1000, 0, 1);
        on_alloc(0xd7000_2000, 0x1000, 0, 1);
        SERIAL.store(saved, Relaxed);
        assert_eq!(tenant(0xd7000_0000, 0x1000).map(|t| t.serial), Some(u64::MAX));
        assert_eq!(tenant(0xd7000_1000, 0x1000).map(|t| t.serial), Some(1));
        assert_eq!(tenant(0xd7000_2000, 0x1000).map(|t| t.serial), Some(2));
    }

    #[test]
    fn stale_overlap_on_realloc_self_heals_and_mode2_skips_write_only() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);

        on_alloc(0xd6000_0000, 0x4000, 0, 1);
        assert_eq!(filter_gpu_write(0xd6000_0000, 0x4000, false, 0xd6000_0000, 0x400000, 2), WriteFilter::SkipAll { cpu_written: false });

        // Re-allocated as CPU-readback without prior on_free -> must self-heal!
        on_alloc(0xd6000_0000, 0x4000, 2, 1);
        assert_eq!(filter_gpu_write(0xd6000_0000, 0x4000, false, 0xd6000_0000, 0x400000, 2), WriteFilter::KeepWhole);

        // Mode 2 skips cpu_access=1 (CPU-write only) readbacks too.
        on_alloc(0xd6010_0100, 0x200, 1, 1);
        assert_eq!(filter_gpu_write(0xd6010_0100, 0x200, false, 0xd6000_0000, 0x400000, 2), WriteFilter::SkipAll { cpu_written: true });
    }

    #[test]
    fn mode2_flags_single_gpu_only_write_when_the_shadow_shares_its_page() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);
        let page = 0xd6000_0000;
        let subpage = page + 0x100;
        on_alloc(subpage, 0x200, 0, 1);
        on_alloc(page + 0x1000, 0x1000, 0, 1);

        for level in [1, 2] {
            for dedicated in [false, true] {
                assert_eq!(
                    filter_gpu_write(subpage, 0x200, dedicated, page, 0x2000, level),
                    WriteFilter::SkipAll { cpu_written: true },
                );
            }
            assert_eq!(
                filter_gpu_write(subpage, 0x200, true, subpage, 0x200, level),
                WriteFilter::SkipAll { cpu_written: false },
            );
            assert_eq!(
                filter_gpu_write(page + 0x1000, 0x1000, false, page, 0x2000, level),
                WriteFilter::SkipAll { cpu_written: false },
            );
        }
    }

    #[test]
    fn mode2_flags_filtered_gpu_only_subrange_on_a_shared_page() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);
        let page = 0xd6000_0000;
        on_alloc(page, 0x800, 0, 1);
        on_alloc(page + 0x800, 0x800, 1, 1);

        assert_eq!(
            filter_gpu_write(page, 0x1000, false, page, 0x1000, 1),
            WriteFilter::KeepSubranges {
                ranges: vec![(page as usize + 0x800, page as usize + 0x1000)],
                cpu_written: true,
            },
        );
    }

    #[test]
    fn wide_write_flags_cpu_writes_only_when_their_range_is_filtered() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);
        let addr = 0xd6000_0000;
        on_alloc(addr, 0x1000, 0, 1);
        on_alloc(addr + 0x1000, 0x1000, 1, 1);
        on_alloc(addr + 0x2000, 0x1000, 3, 1);

        assert_eq!(
            filter_gpu_write(addr, 0x2000, false, addr, 0x3000, 2),
            WriteFilter::SkipAll { cpu_written: true },
        );
        assert_eq!(
            filter_gpu_write(addr, 0x3000, false, addr, 0x3000, 2),
            WriteFilter::KeepSubranges {
                ranges: vec![(addr as usize + 0x2000, addr as usize + 0x3000)],
                cpu_written: true,
            },
        );
        assert_eq!(
            filter_gpu_write(addr, 0x3000, false, addr, 0x3000, 1),
            WriteFilter::KeepSubranges {
                ranges: vec![(addr as usize + 0x1000, addr as usize + 0x3000)],
                cpu_written: false,
            },
        );
    }

    #[test]
    fn picked_obeys_write_filter_levels() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);
        for (access, expected) in [
            (0, [false, true, true]),
            (1, [false, false, false]),
            (2, [false, false, false]),
            (3, [false, false, false]),
        ] {
            let addr = 0xd6000_0000 + u64::from(access) * 0x1000;
            on_alloc(addr, 0x1000, access, 1);
            assert_eq!([0, 1, 2].map(|level| skip_picked_at_level(addr, 0x1000, true, level)), expected);
            assert_eq!(skip_picked(addr, 0x1000, true), expected[usize::from(write_filter())]);
        }
    }

    #[test]
    fn mode2_picked_skips_only_isolated_gpu_only_buffers() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);
        let page = 0xd6000_0000;
        let subpage = page + 0x1000;
        on_alloc(page, 0x1000, 0, 1);
        on_alloc(subpage, 0x800, 0, 1);
        on_alloc(subpage + 0x800, 0x800, 1, 1);

        for (start, len, dedicated, isolated) in [
            (page, 0x1000, false, true),
            (subpage, 0x800, true, true),
            (subpage, 0x800, false, false),
        ] {
            assert_eq!([1, 2].map(|level| skip_picked_at_level(start, len, dedicated, level)), [isolated; 2]);
            assert_eq!(skip_picked(start, len, dedicated), isolated && write_filter() != 0);
        }
    }

    #[test]
    fn new_bucket_generation_rejects_a_warm_tls_tenant() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);
        let addr = 0xd7000_0000;
        for i in 0..128 {
            on_alloc(addr + i * 0x1000, 0x1000, 0, 1);
        }
        let previous = tenant(addr, 0x1000).unwrap().serial;
        let bucket = range_bucket_gen(addr, 0x1000);
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| on_alloc(addr, 0x80000, 1, 1));
            while range_bucket_gen(addr, 0x1000) == bucket && !writer.is_finished() {
                std::hint::spin_loop();
            }
            let current = tenant(addr, 0x1000).unwrap();
            writer.join().unwrap();
            assert_ne!(range_bucket_gen(addr, 0x1000), bucket);
            assert_ne!(current.serial, previous);
            assert_eq!(current.cpu_access, 1);
        });
    }

    #[test]
    fn reallocation_cannot_inherit_a_previous_uploads_sync() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);
        let addr = 0xd7000_0000;
        on_alloc(addr, 0x1000, 0, 1);
        let previous = tenant(addr, 0x1000).unwrap().serial;
        let bucket = range_bucket_gen(addr, 0x1000);
        std::thread::scope(|scope| scope.spawn(|| on_alloc(addr, 0x1000, 0, 1)).join().unwrap());
        assert_ne!(range_bucket_gen(addr, 0x1000), bucket);
        let current = tenant(addr, 0x1000).unwrap().serial;
        assert_ne!(current, previous);

        mark_gpu_only_synced(addr, addr + 0x1000, Some(previous));
        assert!(!is_gpu_only_range_synced(addr, 0x800, Some(current)));
        mark_gpu_only_synced(addr, addr + 0x1000, Some(current));
        assert!(is_gpu_only_range_synced(addr, 0x800, Some(current)));
        assert!(!is_gpu_only_range_synced(addr, 0x800, Some(previous)));
        assert!(!is_gpu_only_range_synced(addr, 0x800, Some(0)));
    }

    #[cfg(windows)]
    #[test]
    fn refreshing_one_shadow_cannot_hide_another_shadows_tenant_change() {
        use crate::shadow::Shadow;
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(2);
        if !tenant_fix() {
            return;
        }

        #[repr(align(4096))]
        struct Aligned([u8; 4096]);
        let mut title = Aligned([1; 4096]);
        let mut a = [0; 4096];
        let mut b = [0; 4096];
        let at = title.0.as_ptr() as usize;
        on_alloc(at as u64, 4096, 0, 1);
        let first = Shadow::unbacked(at as u64, a.as_mut_ptr(), 4096, false);
        assert_eq!(first.update(at, 4096), 4096);
        assert!(first.nothing_new(at, 4096));
        assert_eq!(a, [1; 4096]);

        title.0.fill(2);
        on_alloc(at as u64, 4096, 0, 1);
        let second = Shadow::unbacked(at as u64, b.as_mut_ptr(), 4096, false);
        assert_eq!(second.update(at, 4096), 4096);
        assert_eq!(b, [2; 4096]);
        assert!(!first.nothing_new_fast(at, 4));
        assert!(!first.nothing_new(at, 4));
        assert_eq!(first.update(at, 4), 4096);
        assert_eq!(a, [2; 4096]);
        on_free(at as u64);
    }

    #[test]
    fn subrange_gpu_only_sync_tracks_and_invalidates_on_write() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset(1);

        // Two page-isolated GPU-only sub-allocations and one CPU-writable one
        // inside a big heap slab.
        on_alloc(0xd7000_0000, 0x4000, 0, 1);
        on_alloc(0xd7000_4000, 0x4000, 0, 1);
        on_alloc(0xd7000_8000, 0x4000, 1, 1);
        // Unaligned GPU-only sub-allocation (not page-isolated -> never skipped).
        on_alloc(0xd7000_c100, 0x800, 0, 1);

        // Before initial sync, nothing is skipped.
        assert!(!is_gpu_only_range_synced(0xd7000_0000, 0x4000, None));
        assert!(!is_gpu_only_range_synced(0xd7000_4000, 0x2000, None));

        // Partial update covering only half of alloc 1 must NOT mark it synced.
        mark_gpu_only_synced(0xd7000_0000, 0xd7000_2000, None);
        assert!(!is_gpu_only_range_synced(0xd7000_0000, 0x2000, None));

        // Full update covering alloc 1 and alloc 2 marks both synced, leaves
        // cpu_access=1 and unaligned untouched.
        mark_gpu_only_synced(0xd7000_0000, 0xd7001_0000, None);
        assert!(is_gpu_only_range_synced(0xd7000_0000, 0x4000, None));
        assert!(is_gpu_only_range_synced(0xd7000_4000, 0x2000, None));
        assert!(!is_gpu_only_range_synced(0xd7000_8000, 0x4000, None));
        assert!(!is_gpu_only_range_synced(0xd7000_c100, 0x800, None));

        // Host copy / DirectStorage write overlapping alloc 1 invalidates ONLY
        // alloc 1; alloc 2 stays synced.
        invalidate_synced(0xd7000_1000, 0x100);
        assert!(!is_gpu_only_range_synced(0xd7000_0000, 0x4000, None));
        assert!(is_gpu_only_range_synced(0xd7000_4000, 0x4000, None));

        // Freeing alloc 2 invalidates it immediately.
        on_free(0xd7000_4000);
        assert!(!is_gpu_only_range_synced(0xd7000_4000, 0x4000, None));
    }
}
