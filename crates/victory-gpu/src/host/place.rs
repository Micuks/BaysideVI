//! The title's buffer copies, done on the card at their place in the list
//! (`VICTORY_COPIES_IN_PLACE`, on by default; `0`: all at submission, on the
//! CPU, as before).
//!
//! A buffer copy was done in title memory when its list was submitted, before
//! any draw of the submission ran, and the host copies refreshed after it.
//! That is another order than the list's: draws ahead of the copy read what
//! it put; of two copies to the same bytes with a draw behind each, both
//! draws read the second; a source that a dispatch of the same submission
//! writes first was read as it was before it; and a destination the
//! submissions in the air still read changed under them (where its host copy
//! has one side only, `crate::shadow::card_all`).
//!
//! Now the list copies, in the destination's host copy: out of the source's
//! host copy where shaders write that one, else out of upload memory of the
//! list that takes the source's bytes when the list is submitted (a source
//! shaders never wrote is the title's CPU's, or a copy's put there earlier in
//! the submission). What is written there is a shader's write from then on:
//! the bytes are declared, and what the card made of them is put into title
//! memory before the title is told of the submission.
//!
//! Title memory takes the copy at submission as well, as it did: fills of
//! upload memory, textures and host copies that lie over the same bytes read
//! it there. The reference of the destination's host copy takes the same
//! bytes ([`Shadow::placed_copy`]), so what the landing finds is what the card
//! made of them afterwards (a counter copied to zero and counted up; a source
//! that a shader wrote in between), and nothing is sent up over it. Where
//! flights in the air may write the source or the destination this is left to
//! the landing: what they wrote is not in title memory yet, and what they
//! will put there must not stand over this copy's bytes. If a step of the
//! submission reads the destination on the CPU, it waits for them instead
//! ([`Placed::waits`]).
//!
//! Copies to memory that has no host copy yet are done as before: nothing on
//! the card has read or written it. So are those of more than 8 MiB out of
//! memory shaders do not write (streaming).

use super::*;
use crate::shadow::Shadow;
use std::collections::BTreeMap;
use std::sync::Arc;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COPIES_IN_PLACE").is_none_or(|v| v != "0"))
}

/// The most bytes copied out of memory shaders do not write.
const MOST: usize = 8 << 20;

/// Since the last frame-rate line: copies at their place, their bytes, those
/// out of a host copy, texture copies out of one, fills taken out of a copy's
/// source ([`Sources`]), and copies (into textures too) out of memory in place
/// ([`shaders_own`]).
pub(super) static STATS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Whether a fill of upload memory behind a copy at its place in the same
/// list, all of whose bytes that copy put, takes them from the copy's source
/// (`VICTORY_PLACED_THROUGH`, on; `0`: from where the copy puts them, as
/// before).
///
/// A list of the title's copies a block of constants (0xb0 to 0x2160 bytes)
/// into a buffer and draws with it: the fill of the constants stands behind
/// the copy, in one list. The copy's destination is declared written by the
/// card while any flight that copied there is in the air, so the fill could
/// not be done on the CPU; and it could not be done on the card either, which
/// does such steps in front of the lists (`card_steps`: "a copy at its place
/// in a list writes what it reads"; a submission is only cut between lists,
/// `VICTORY_PLACED_ORDER`). So the submitting thread stood until every flight
/// had landed: 1.4 times a second, 16 to 32 ms each, 11 s of the 375 of
/// play-20261128-170540 (the largest of its waits; "a copy at its place in a
/// list" in the frame lines).
///
/// Why they are the same bytes: the copy is done in title memory at its place
/// among the submission's steps (once no flight may write source or
/// destination, waited for if a step reads the destination), so a fill behind
/// it reads there what the copy's source held a moment before. The list's
/// steps run in order, and [`Sources`] forgets a copy as soon as a later step
/// of the list writes any of its source or destination in title memory; what
/// shaders write there in the list reaches title memory when it has landed,
/// behind both. A source flights may write keeps the fill waiting, or takes it
/// to the card, as any fill of that memory.
///
/// The wait that is gone had a second effect: with nothing in the air title
/// memory takes the copy at once, and a draw behind it that reads those bytes
/// through another host copy found them ([`others`]). So for the copies
/// fills go through, such a draw waits as the fill did ([`Placed::through`]).
fn through() -> bool {
    crate::toggled!("VICTORY_PLACED_THROUGH")
}

fn meet(a: usize, n: usize, b: usize, m: usize) -> bool {
    a < b + m && b < a + n
}

/// A list's copies at their place (destination, source, bytes; the oldest
/// first) that nothing the list does in title memory since has touched.
#[derive(Default)]
pub(super) struct Sources(Vec<(usize, usize, usize)>);

impl Sources {
    /// The list writes title memory at `[at, at + len)`.
    pub(super) fn written(&mut self, at: usize, len: usize) {
        if !self.0.is_empty() {
            self.0.retain(|&(dst, src, n)| !meet(dst, n, at, len) && !meet(src, n, at, len));
        }
    }

    /// The recording has been reset.
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    /// An upload behind this copy can only go through a current CPU source.
    fn note_copy(&mut self, copy: &Placed) {
        if copy.cpu_stale || crate::watch::gpu_only(copy.src, copy.src + copy.len) {
            self.written(copy.dst, copy.len);
        } else {
            self.copied(copy.dst, copy.src, copy.len);
        }
    }

    fn copied(&mut self, dst: usize, src: usize, len: usize) {
        self.written(dst, len);
        // (What its source was copied from, if that was all a copy's: then
        // that stands for it.)
        let from = self.from(src, len).unwrap_or(src);
        if !meet(dst, len, src, len) && !meet(dst, len, from, len) {
            self.0.push((dst, from, len));
        }
    }

    /// Where `[src, src + len)` was copied from, if one copy put all of it,
    /// and that copy's destination.
    fn put(&self, src: usize, len: usize) -> Option<(usize, usize)> {
        let &(dst, from, n) = self.0.iter().rev().find(|&&(dst, _, n)| meet(dst, n, src, len))?;
        (dst <= src && src + len <= dst + n).then(|| (from + (src - dst), dst))
    }

    /// Where `[src, src + len)` was copied from, if one copy put all of it.
    fn from(&self, src: usize, len: usize) -> Option<usize> {
        self.put(src, len).map(|(from, _)| from)
    }

    /// Where a fill of `[src, src + len)` takes its bytes instead of there,
    /// and the destination of the copy it goes through.
    pub(super) fn of(&self, src: usize, len: usize) -> Option<(usize, usize)> {
        if self.0.is_empty() || len == 0 || !through() {
            return None;
        }
        let put = self.put(src, len)?;
        STATS[4].fetch_add(1, Ordering::Relaxed);
        Some(put)
    }
}

/// What the CPU does at submission for a copy at its place in a list.
pub(super) struct Placed {
    pub(super) dst: usize,
    pub(super) src: usize,
    pub(super) len: usize,
    /// The destination's host copy.
    pub(super) shadow: std::sync::Arc<Shadow>,
    /// Upload memory the list copies from, to be given the source's bytes.
    from: Option<usize>,
    /// The authoritative source bytes are on the GPU.
    pub(super) cpu_stale: bool,
    /// A fill of the list behind it took its bytes from the source
    /// ([`Sources::of`]).
    pub(super) through: bool,
}

impl Placed {
    /// Whether its source is read on the CPU when its list is submitted.
    pub(super) fn reads_on_cpu(&self) -> bool {
        self.from.is_some()
    }

    /// Whether flights that write `written` are waited for.
    pub(super) fn waits(&self, written: &[(usize, usize)]) -> Waits {
        if self.cpu_stale {
            return Waits::ForReaders;
        }
        let source = touches(written, self.src, self.src + self.len);
        if source && self.from.is_some() {
            return Waits::Yes;
        }
        match source || touches(written, self.dst, self.dst + self.len) {
            true => Waits::ForReaders,
            false => Waits::No,
        }
    }

    /// At submission, in the order of the steps: the list's upload memory
    /// takes the source's bytes and, if `free` (no flight in the air may write
    /// source or destination), title memory at the destination does. Gives
    /// the bytes if it took them.
    pub(super) fn prepare(&self, free: bool) -> Option<Vec<u8>> {
        if self.cpu_stale || !free && self.from.is_none() {
            return None;
        }
        let mut bytes = vec![0u8; self.len];
        // (What is not there reads as zeros, as any copy's source.)
        copy_mapped(bytes.as_mut_ptr(), self.src as *const u8, self.len, false);
        if let Some(to) = self.from {
            // SAFETY: the list's own upload memory of that many bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, self.len) };
        }
        if !free {
            return None;
        }
        copy_mapped(self.dst as *mut u8, bytes.as_ptr(), self.len, true);
        crate::watch::wrote(self.dst, self.len);
        // Title memory that is not all there was left alone.
        let mut there = vec![0u8; self.len];
        (read_into(self.dst as *const u8, &mut there) && there == bytes).then_some(bytes)
    }
}

/// Whether a copy waits for flights before its submission is prepared: not;
/// yes, as it takes a source on the CPU that they may write; or only if
/// another step of the submission reads its destination on the CPU.
pub(super) enum Waits {
    No,
    ForReaders,
    Yes,
}

/// Whether a refresh of another host copy of a copy's destination, behind the
/// copy, waits for the flights that keep it out of title memory, as a read on
/// the CPU does (`VICTORY_PLACED_OTHERS=1`; `2`: a refresh waits for whatever
/// shaders of flights in the air write through another host copy, too; off: it
/// does not, as before).
///
/// A copy at its place goes into one host copy of its destination (the
/// innermost buffer's). While flights in the air may write its source or
/// destination, which they do as long as one that copied there before has not
/// landed, title memory takes it only when it lands. A draw behind it that
/// reads the same bytes through another host copy (of another buffer over the
/// same memory, or of a view's own bytes, `crate::shadow::exact`) has that copy
/// brought up to date from title memory, where they are not yet: it reads what
/// stood there before the copy, for as long as the flights are in the air. With
/// none in the air (nothing declared) it reads what the copy put. So does a
/// draw of a later submission while the copy's own flight is in the air
/// ([`early::read_elsewhere`]). Whether the title does that is counted
/// (`VICTORY_EARLY_READS`).
///
/// Why this waits and does not give the reader the bytes on the card: they
/// would have to go into every host copy over the destination. Not declared as
/// written there, the next refresh of that copy may put title memory's older
/// bytes over them while a list that reads them is in the air (the CPU writes
/// a copy with one side at once), and where title memory ends as it was the
/// copy keeps them for good, since nothing differs. Declared, the landing would
/// put the bytes of both copies into title memory, and what a shader made of
/// them in the first (a counter copied to zero and counted up) may end under
/// the second's zeros.
pub(super) fn others() -> u32 {
    static ON: OnceLock<u32> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_PLACED_OTHERS").ok().as_deref() {
        None | Some("0") => 0,
        Some("2") => 2,
        Some(_) => 1,
    })
}

/// Whether a step of `runs` reads on the CPU what one of their copies at its
/// place, ahead of it, waits for its readers ([`Waits::ForReaders`]) with. (A
/// reader ahead of the copy wants what was there before it, and the steps are
/// done in this order: `VICTORY_PLACED_READERS=0` counts those as well, as
/// before.)
pub(super) fn read_by(runs: &[&HostList], written: &[(usize, usize)]) -> bool {
    read_by_but(runs, written, |_, _| false)
}

/// Whether what is done on the card for a submission in front of its lists
/// ([`card_steps`]) leaves the wait that its copies at their place are due
/// ([`read_by`]) to the CPU's steps that remain (`VICTORY_PLACED_STEPS`, on;
/// `0`: such a submission waits for nothing, as before).
///
/// A fill that the flights are in the way of is done on the card, and with
/// that the submission went on without a wait of any kind. What is done on
/// the card is only compared with what a copy at its place reads and writes,
/// not the steps left to the CPU: of a copy whose source a flight writes, and
/// whose destination none does, a fill, a texture or a step of ours behind it
/// read the destination in title memory, which takes the copy when it lands.
pub(super) fn steps_wait() -> bool {
    crate::toggled!("VICTORY_PLACED_STEPS")
}

/// [`read_by`] without the steps `done` elsewhere (the list, the place in it).
pub(super) fn read_by_but(runs: &[&HostList], written: &[(usize, usize)], done: impl Fn(&HostList, usize) -> bool) -> bool {
    static ALL: OnceLock<bool> = OnceLock::new();
    let all = *ALL.get_or_init(|| std::env::var_os("VICTORY_PLACED_READERS").is_some_and(|v| v == "0"));
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    // The copies so far whose readers wait, each with its host copy, where
    // a refresh of another one is a reader too ([`others`], and those a
    // fill went through).
    let mut put: Vec<(usize, usize, usize)> = Vec::new();
    let others = others() > 0;
    let waits = |p: &Placed| matches!(p.waits(written), Waits::ForReaders);
    if all {
        for list in runs {
            let steps = &list.deferred().copies;
            let placed = steps.iter().filter_map(|s| if let Step::Placed(p) = s { Some(p) } else { None });
            let placed: Vec<_> = placed.filter(|p| waits(p)).map(|p| (p.dst, p.dst + p.len)).collect();
            join_ranges(&mut ranges, placed);
        }
    }
    runs.iter().any(|list| {
        list.deferred().copies.iter().enumerate().any(|(i, step)| {
            if done(list, i) {
                return false;
            }
            // What reads, by kind ([`READERS`]).
            let (read, kind) = match step {
                Step::Placed(p) => {
                    let read = p.from.is_some() && touches(&ranges, p.src, p.src + p.len);
                    let kept = waits(p);
                    if !all && kept {
                        join_ranges(&mut ranges, [(p.dst, p.dst + p.len)]);
                    }
                    if (others || p.through) && kept {
                        put.push((p.dst, p.len, std::sync::Arc::as_ptr(&p.shadow) as usize));
                    }
                    (read, 0)
                }
                _ if ranges.is_empty() => (false, 0),
                Step::Refresh(shadow, at, len) if !put.is_empty() => {
                    let own = std::sync::Arc::as_ptr(shadow) as usize;
                    (put.iter().any(|&(dst, n, s)| s != own && meet(dst, n, *at, *len)), 5)
                }
                &Step::Copy(_, src, len, _) => (touches(&ranges, src, src + len), 1),
                &Step::Fill(_, src, len, _) => (touches(&ranges, src, src + len), 2),
                Step::Texture(staging) => {
                    let (at, len) = staging.memory();
                    (touches(&ranges, at, at + len), 3)
                }
                Step::Host(_, (from, to)) => (touches(&ranges, *from, *to), 4),
                _ => (false, 0),
            };
            #[cfg(feature = "diagnostics")]
            if read {
                READERS[kind].fetch_add(1, Ordering::Relaxed);
            }
            let _ = kind;
            read
        })
    })
}

/// Diagnostics: the steps found reading what a copy at its place writes
/// ([`read_by`]) since the last frame line: another such copy, a buffer copy,
/// a fill, a texture, a step of ours, a refresh of another host copy.
#[cfg(feature = "diagnostics")]
pub(super) static READERS: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

fn enhanced_barriers(host: &Host) -> bool {
    static ENHANCED: OnceLock<bool> = OnceLock::new();
    *ENHANCED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        known.is_ok() && o.EnhancedBarriersSupported.as_bool()
    })
}

/// Everything recorded so far is done, and seen, before what follows.
///
/// # Safety
/// An open list.
pub(super) unsafe fn wait_for_all(host: &Host, list: &ID3D12GraphicsCommandList) {
    // SAFETY: the caller's.
    unsafe {
        if enhanced_barriers(host) && let Ok(list) = list.cast::<ID3D12GraphicsCommandList7>() {
            let all = [D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_ALL,
                SyncAfter: D3D12_BARRIER_SYNC_ALL,
                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            }];
            list.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: all.as_ptr(),
                },
            }]);
            return;
        }
        let alias = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    pResourceAfter: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        list.ResourceBarrier(&[alias, uav]);
    }
}

/// Changes access on a layoutless buffer in an enhanced barrier scope.
///
/// # Safety
/// An open list, a live resource in the enhanced scope, and matching access.
unsafe fn capture_access(list: &ID3D12GraphicsCommandList7, src: &ID3D12Resource, to_copy: bool) {
    let all = (D3D12_BARRIER_SYNC_ALL, D3D12_BARRIER_ACCESS_COMMON);
    let copy = (D3D12_BARRIER_SYNC_COPY, D3D12_BARRIER_ACCESS_COPY_SOURCE);
    let (before, after) = if to_copy { (all, copy) } else { (copy, all) };
    let barrier = D3D12_BUFFER_BARRIER {
        SyncBefore: before.0,
        SyncAfter: after.0,
        AccessBefore: before.1,
        AccessAfter: after.1,
        // SAFETY: the barrier borrows the resource for this call.
        pResource: unsafe { std::mem::transmute_copy(src) },
        Offset: 0,
        Size: u64::MAX,
    };
    // SAFETY: the caller's. The barrier lives through the call.
    unsafe {
        list.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: &barrier },
        }]);
    }
}

/// The host copy of `[src, src + len)` if shaders write it: what it holds at
/// a place in a list is not what title memory holds at submission. A copy of
/// memory only the GPU uses (`crate::watch::gpu_only`) is all there is of it:
/// title memory there holds nothing current.
///
/// Memory in place (`crate::port`, the title's heap of 32-bit addresses) is
/// the title's own, and shaders write it there: nothing declares that, so a
/// copy out of it that the CPU takes at submission waits for nothing and has
/// what stood there before the submission's own shaders and those in the air.
/// With `VICTORY_PLACED_IN_PLACE=1` the list copies it out of there at its
/// place, as the console does; off by default until a run says how many there
/// are ([`STATS`]).
fn shaders_own(src: usize, len: usize, size_copy: bool) -> Option<std::sync::Arc<Shadow>> {
    let found = crate::shadow::peek(src as u64, len as u64)?;
    if found.in_place() {
        STATS[5].fetch_add(1, Ordering::Relaxed);
        return (size_copy || in_place()).then_some(found);
    }
    (found.written() || found.gpu_only() || bvh_size_copy_enabled() && found.stores_kept()).then_some(found)
}

/// `VICTORY_PLACED_IN_PLACE=1` ([`shaders_own`]).
fn in_place() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PLACED_IN_PLACE"))
}

/// Include buffers the BVH builder writes by address when choosing a GPU copy source.
pub fn bvh_size_copy_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_SIZE_COPY").is_some_and(|v| v == "1"))
}

/// The directory can name a GPU source even when no title buffer covers it.
fn mapped_source(src: usize, len: usize) -> Option<crate::memory::GpuSource> {
    if !bvh_size_copy_enabled() {
        return None;
    }
    let source = crate::memory::gpu_source(src as u64, len as u64)?;
    let shadow = &source.shadow;
    (len <= LATE_MOST || shadow.written() || shadow.gpu_only() || shadow.stores_kept()).then_some(source)
}

const LATE_MOST: usize = 64;

/// A recording-local slice of a persistently mapped, list-owned readback.
pub(super) struct Back {
    target: Arc<Target>,
    src: usize,
    chunk: usize,
    offset: usize,
    /// Number of bottom-of-pipe writes recorded before this capture.
    pub(super) earlier_writes: usize,
}

/// Answer bytes and GPU uploads owned by one execution of a recording.
pub(super) struct CopyAnswers {
    pub(super) epilogue: Option<HostList>,
    sources: BTreeMap<(usize, usize), Vec<crate::dxr::AnswerPatch>>,
}

impl CopyAnswers {
    pub(super) fn patches(&self, back: &Back) -> &[crate::dxr::AnswerPatch] {
        self.sources.get(&(back.src, back.target.len)).map_or(&[], Vec::as_slice)
    }
}

pub(super) struct ReadbackChunk {
    buffer: ReadBack,
    data: usize,
    used: usize,
    size: usize,
}

impl Drop for ReadbackChunk {
    fn drop(&mut self) {
        // SAFETY: this is the mapping made when the chunk was allocated.
        unsafe { self.buffer.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 })) };
    }
}

struct Target {
    at: usize,
    len: usize,
    retired: std::sync::atomic::AtomicBool,
}

static TARGETS: Mutex<Vec<std::sync::Weak<Target>>> = Mutex::new(Vec::new());

pub(crate) fn mapping_changed(at: usize, end: usize) {
    if !bvh_size_copy_enabled() || at >= end {
        return;
    }
    retire_targets(at, end);
}

pub(crate) fn retire_targets(at: usize, end: usize) {
    let mut targets = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
    targets.retain(|target| {
        let Some(target) = target.upgrade() else { return false };
        if target.at < end && at < target.at + target.len {
            target.retired.store(true, Ordering::Release);
            return false;
        }
        true
    });
}

impl Target {
    fn new(at: usize, len: usize) -> Arc<Self> {
        let _mapping = crate::watch::title_memory_reading();
        let mut targets = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
        targets.retain(|target| target.strong_count() != 0);
        let target = Arc::new(Self {
            at,
            len,
            // A reservation can be committed before this capture lands.
            retired: std::sync::atomic::AtomicBool::new(false),
        });
        targets.push(Arc::downgrade(&target));
        target
    }
}

impl Back {
    pub(super) fn land(&self, chunks: &[ReadbackChunk], patches: &[crate::dxr::AnswerPatch]) {
        let target = &self.target;
        let mapping = crate::watch::title_memory_reading();
        let answers = crate::dxr::copy_back_mapped(&mapping);
        let _targets = TARGETS.lock().unwrap_or_else(|e| e.into_inner());
        if target.retired.load(Ordering::Acquire)
            || !crate::soft::capture_target_there(target.at, target.len)
        {
            return;
        }
        let from = (chunks[self.chunk].data + self.offset) as *const u8;
        // SAFETY: the slice belongs to this capture and the GPU has finished.
        let from = unsafe { std::slice::from_raw_parts(from, target.len) };
        if patches.is_empty() {
            publish_back(target.at, from, answers.as_ref());
        } else {
            let mut bytes = from.to_vec();
            for patch in patches {
                bytes[patch.offset..][..patch.bytes().len()].copy_from_slice(patch.bytes());
            }
            publish_back(target.at, &bytes, answers.as_ref());
        }
    }
}

/// Publish a capture while the caller keeps the destination mapping and
/// active DXR answers stable.
pub(crate) fn publish_back(at: usize, from: &[u8], answers: Option<&crate::dxr::CopyBack>) -> usize {
    let parts = [(0, from.len())];
    let unprotected = answers.and_then(|answers| answers.keep_answers(at, &parts));
    let mut written = 0;
    for &(start, end) in unprotected.as_deref().unwrap_or(&parts) {
        let dst = at + start;
        let piece = &from[start..end];
        let done = if piece.len() <= LATE_MOST {
            publish_span(dst, piece, &mut [0; LATE_MOST])
        } else {
            publish_span(dst, piece, &mut [0; 4096])
        };
        written += done;
    }
    written
}

/// Stage each source slice before storing through a native or software view.
fn publish_span(mut at: usize, from: &[u8], scratch: &mut [u8]) -> usize {
    let mut written = 0;
    for piece in from.chunks(scratch.len()) {
        let bytes = &mut scratch[..piece.len()];
        bytes.copy_from_slice(piece);
        let mut native = |dst: usize, host: *mut u8, len: usize| {
            let done = if crate::soft::leaving(dst, dst + len) {
                0
            } else {
                let writing = crate::watch::kernel_writing(dst, len);
                // SAFETY: `host` and `len` identify part of this scratch slice.
                let done = write_readback(dst, unsafe { std::slice::from_raw_parts(host, len) });
                writing.written(dst, done);
                done
            };
            if done < len {
                crate::watch::lost("captured buffer copy", dst + done, len - done);
            }
            done
        };
        written += crate::soft::through_counted(at, bytes.as_mut_ptr(), bytes.len(), true, &mut native)
            .unwrap_or_else(|| native(at, bytes.as_mut_ptr(), bytes.len()));
        at += bytes.len();
    }
    written
}

/// The virtual ranges and the backing bytes of any mapped views.
#[derive(Default)]
pub(super) struct CopyRanges {
    virtuals: Vec<(usize, usize)>,
    backing: Vec<(usize, u64, u64)>,
}

impl CopyRanges {
    pub(super) const fn new() -> Self {
        Self { virtuals: Vec::new(), backing: Vec::new() }
    }

    fn add(&mut self, at: usize, end: usize) {
        join_ranges(&mut self.virtuals, [(at, end)]);
        crate::inplace::view_spans(at, end, |from, to, section, offset| {
            self.backing.push((section, offset, offset + (to - from) as u64));
        });
    }

    fn add_writes(&mut self, writes: &[(usize, crate::queue::Written, usize)]) {
        for &(at, _, bytes) in writes {
            self.add(at, at + bytes);
        }
    }

    pub(super) fn extend(&mut self, other: &Self) {
        if !other.is_empty() {
            join_ranges(&mut self.virtuals, other.virtuals.iter().copied());
            self.backing.extend_from_slice(&other.backing);
        }
    }

    pub(super) fn virtuals(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.virtuals.iter().copied()
    }

    pub(super) fn clear(&mut self) {
        self.virtuals.clear();
        self.backing.clear();
    }

    pub(super) fn is_empty(&self) -> bool {
        self.virtuals.is_empty()
    }

    fn touches_copy(&self, dst: usize, src: usize, len: usize) -> bool {
        self.touches(src, src + len) || self.touches(dst, dst + len)
    }

    /// CPU preparation of a later list can otherwise replace GPU source bytes.
    pub(super) fn overwritten_by(&self, list: &HostList) -> bool {
        if self.is_empty() {
            return false;
        }
        list.deferred().copies.iter().any(|step| match step {
            &Step::Copy(dst, _, len, _) => self.touches(dst, dst + len),
            Step::Placed(p) if !p.cpu_stale => self.touches(p.dst, p.dst + p.len),
            _ => false,
        })
    }

    pub(super) fn touches(&self, at: usize, end: usize) -> bool {
        if at >= end {
            return false;
        }
        if touches(&self.virtuals, at, end) {
            return true;
        }
        let mut hit = false;
        if !self.backing.is_empty() {
            crate::inplace::view_spans(at, end, |from, to, section, offset| {
                let limit = offset + (to - from) as u64;
                hit |= self.backing.iter().any(|&(id, start, end)| {
                    id == section && start < limit && offset < end
                });
            });
        }
        hit
    }
}

/// Reads or overwrites that need a pending copy to have reached title memory.
pub(super) fn needs_landing(list: &HostList, ranges: &CopyRanges) -> bool {
    if ranges.is_empty() {
        return false;
    }
    let deferred = list.deferred();
    if deferred.copy_backs.iter().any(|b| ranges.touches_copy(b.target.at, b.src, b.target.len))
        || deferred.texture_backs.iter().any(|b| {
            let (at, end) = b.range();
            ranges.touches(at, end)
        })
        || deferred.backs.iter().any(|&(_, at, [row, rows, pitch])| {
            rows != 0 && ranges.touches(at, at + (rows - 1) * pitch + row)
        })
    {
        return true;
    }
    deferred.copies.iter().any(|step| {
        let hit = |at, len| ranges.touches(at, at + len);
        match step {
            &Step::Copy(dst, src, len, _) => hit(src, len) || hit(dst, len),
            &Step::Fill(_, src, len, _) => hit(src, len),
            &Step::Refresh(_, at, len) | &Step::GpuWrite(_, at, len) => hit(at, len),
            Step::Texture(upload) => {
                let (at, len) = upload.staging.memory();
                hit(at, len)
            }
            &Step::Host(_, (from, to)) => ranges.touches(from, to),
            Step::Placed(p) => ranges.touches_copy(p.dst, p.src, p.len),
        }
    })
}

pub(super) fn cut_for(runs: &[&HostList]) -> Option<usize> {
    if runs.len() < 2 {
        return None;
    }
    cut_for_copies(runs)
}

fn cut_for_copies(runs: &[&HostList]) -> Option<usize> {
    let mut written = CopyRanges::default();
    let mut sources = CopyRanges::default();
    let mut late_writes = CopyRanges::default();
    let mut seen = std::collections::HashSet::new();
    for (i, list) in runs.iter().enumerate() {
        if !seen.insert(std::ptr::from_ref(*list)) {
            return Some(i);
        }
        if copies_need_writes(list, &late_writes) || sources.overwritten_by(list) {
            return Some(i);
        }
        if !written.is_empty() {
            // Include refreshes found by the heap pass, normally taken
            // just before submission.
            list.take_given();
            list.take_coming();
            if needs_landing(list, &written) {
                return Some(i);
            }
        }
        let deferred = list.deferred();
        written.extend(&deferred.copy_ranges);
        sources.extend(&deferred.copy_sources);
        late_writes.add_writes(&deferred.writes);
    }
    None
}

fn copies_need_writes(list: &HostList, writes: &CopyRanges) -> bool {
    if writes.is_empty() {
        return false;
    }
    let deferred = list.deferred();
    deferred.copy_backs.iter().any(|b| writes.touches_copy(b.target.at, b.src, b.target.len))
        || deferred.copies.iter().any(|step| match step {
            &Step::Copy(dst, src, len, _) => writes.touches_copy(dst, src, len),
            Step::Placed(p) => writes.touches_copy(p.dst, p.src, p.len),
            _ => false,
        })
}

pub(super) fn copies_need_pending_writes(runs: &[&HostList], line: &Line) -> bool {
    let mut pending = std::iter::once(line.in_hand.as_slice()).chain(line.line.iter().map(Late::writes))
        .filter(|writes| !writes.is_empty()).peekable();
    if pending.peek().is_none() {
        return false;
    }
    let mut writes = CopyRanges::default();
    for pending_writes in pending {
        writes.add_writes(pending_writes);
    }
    runs.iter().any(|list| copies_need_writes(list, &writes))
}

impl HostList {
    pub(super) fn has_captures(&self) -> bool {
        !self.deferred().copy_backs.is_empty()
    }

    pub(crate) fn copy_needs_earlier_writes(&self, dst: usize, src: usize, len: usize) -> bool {
        let mut writes = CopyRanges::default();
        writes.add_writes(&self.deferred().writes);
        writes.touches_copy(dst, src, len)
    }

    pub(crate) fn separate_copy_buffer_states(&self) {
        self.deferred().separate_buffer_states = true;
    }

    pub(crate) fn ends_copy_recording(&self) -> bool {
        let deferred = self.deferred();
        deferred.separate_buffer_states || !deferred.copy_ranges.is_empty()
    }

    /// Captures the GPU value at this command in a recording that starts
    /// after the preceding buffer states have decayed to COMMON.
    pub(crate) fn capture_copy<'a>(
        dst: usize,
        src: usize,
        len: usize,
        recording: impl FnOnce(bool) -> &'a HostList,
    ) -> bool {
        if !bvh_size_copy_enabled() {
            return false;
        }
        if let Some(shadow) = crate::shadow::peek(src as u64, len as u64).filter(|s| {
            s.written() || s.gpu_only() || s.stores_kept() || len <= LATE_MOST && s.in_place()
        }) {
            let list = recording(true);
            shadow.refresh(list, src as u64, len as u64);
            list.capture_buffer(dst, len, src, &shadow.buffer, shadow.offset(src as u64), D3D12_RESOURCE_STATE_COMMON);
            return true;
        }
        if let Some(source) = mapped_source(src, len) {
            let list = recording(true);
            source.shadow.refresh(list, source.title, len as u64);
            list.deferred().copy_leases.extend(source.leases);
            list.capture_buffer(dst, len, src, &source.buffer, source.offset, D3D12_RESOURCE_STATE_COMMON);
            return true;
        }
        false
    }

    fn capture_buffer(
        &self,
        dst: usize,
        len: usize,
        title_src: usize,
        src: &ID3D12Resource,
        src_offset: u64,
        state: D3D12_RESOURCE_STATES,
    ) {
        let host = host().expect("a live host list has a host");
        self.keep(src);
        let target = Target::new(dst, len);
        let mut deferred = self.deferred();
        let chunks = &mut deferred.copy_chunks;
        if chunks.last().is_none_or(|c| len > c.size - c.used) {
            let size = len.max(4096);
            let buffer = host.read_back_pooled(size as u64)
                .unwrap_or_else(|| fail(format_args!("no readback buffer for a GPU title copy")));
            let mut data = std::ptr::null_mut();
            // SAFETY: our readback allocation, mapped until its list is reset.
            if unsafe { buffer.Map(0, None, Some(&mut data)) }.is_err() || data.is_null() {
                fail(format_args!("could not map the readback buffer for a GPU title copy"));
            }
            chunks.push(ReadbackChunk { buffer, data: data as usize, used: 0, size });
        }
        let chunk = chunks.len() - 1;
        let slice = &mut chunks[chunk];
        let offset = slice.used;
        slice.used += len;
        let readback: &ID3D12Resource = &slice.buffer;
        let source = D3D12_RESOURCE_STATE_COPY_SOURCE;
        let change = state.0 & source.0 == 0;
        // Upload buffers stay in GENERIC_READ, which includes COPY_SOURCE.
        // A mutable buffer starts in the known state supplied by its
        // recorder. Restore that state for the commands behind this copy.
        // SAFETY: an open list, live resources, and in-bounds copy ranges.
        unsafe {
            let common = state == D3D12_RESOURCE_STATE_COMMON;
            if common {
                wait_for_all(host, &self.list);
            }
            let enhanced = if common && enhanced_barriers(host) {
                self.list.cast::<ID3D12GraphicsCommandList7>().ok()
            } else {
                None
            };
            if let Some(list) = &enhanced {
                capture_access(list, src, true);
            } else if change {
                self.list.ResourceBarrier(&[transition(src, state, source)]);
            }
            self.list.CopyBufferRegion(readback, offset as u64, src, src_offset, len as u64);
            if let Some(list) = &enhanced {
                capture_access(list, src, false);
            } else if change {
                self.list.ResourceBarrier(&[transition(src, source, state)]);
            }
        }
        let earlier_writes = deferred.writes.len();
        deferred.copy_backs.push(Back { target, src: title_src, chunk, offset, earlier_writes });
        deferred.copy_ranges.add(dst, dst + len);
        if title_src != 0 {
            deferred.copy_sources.add(title_src, title_src + len);
        }
        deferred.placed.written(dst, len);
        deferred.title_written();
        self.changed_something();
    }

    /// Copies `len` bytes of title memory at `src` to `dst`, at this place of
    /// the list (see the file). `false` if it is to be done at submission.
    #[cfg(test)]
    pub(crate) fn place_copy(&self, dst: usize, src: usize, len: usize) -> bool {
        Self::place_copy_in(dst, src, len, |_| self)
    }

    pub(crate) fn place_copy_in<'a>(
        dst: usize,
        src: usize,
        len: usize,
        recording: impl FnOnce(bool) -> &'a HostList,
    ) -> bool {
        if !on() {
            return false;
        }
        let Some(host) = host() else {
            return false;
        };
        // Into memory only the GPU uses: its host copy, made now if there is
        // none yet (a copy into title memory at submission would reach no
        // copy, and nothing brings title memory up there).
        let to = if crate::watch::gpu_only(dst, dst + len) {
            crate::shadow::find(dst as u64, len as u64)
        } else {
            crate::shadow::peek(dst as u64, len as u64)
        };
        let Some(to) = to.filter(|s| !s.in_place()) else {
            return false;
        };
        let own = shaders_own(src, len, len <= LATE_MOST && bvh_size_copy_enabled());
        let mapped = own.is_none().then(|| mapped_source(src, len)).flatten();
        let cpu_stale = mapped.is_some() || own.is_some();
        if !cpu_stale && len > MOST {
            return false;
        }
        let list = recording(cpu_stale);
        let isolated = cpu_stale && list.deferred().separate_buffer_states;
        let scratch = if cpu_stale {
            None
        } else {
            let Some(scratch) = list.scratch_at(len as u64) else { return false };
            Some(scratch)
        };
        let at = to.offset(dst as u64);
        to.refresh(list, dst as u64, len as u64);
        let gpu = own.as_ref().map(|from| (&from.buffer, from.offset(src as u64), from, src as u64))
            .or_else(|| mapped.as_ref().map(|source| (&source.buffer, source.offset, &source.shadow, source.title)));
        let common = D3D12_RESOURCE_STATE_COMMON;
        let source = D3D12_RESOURCE_STATE_COPY_SOURCE;
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        // SAFETY: an open list and in-bounds copies. The refreshes, scratch
        // and arena leases hold the resources until execution is done.
        unsafe {
            wait_for_all(host, &list.list);
            if let Some((buffer, offset, from, title)) = gpu {
                from.refresh(list, title, len as u64);
                let same = buffer.as_raw() == to.buffer.as_raw();
                if isolated {
                    list.list.ResourceBarrier(&[transition(buffer, common, source)]);
                    if !same {
                        list.list.ResourceBarrier(&[transition(&to.buffer, common, dest)]);
                    }
                }
                if same {
                    let between = list.between(host, len as u64)
                        .unwrap_or_else(|| fail(format_args!("no intermediate buffer for a placed copy")));
                    list.list.CopyBufferRegion(&between, 0, buffer, offset, len as u64);
                    let turn = transition(&between, dest, source);
                    if isolated {
                        list.list.ResourceBarrier(&[turn, transition(buffer, source, dest)]);
                    } else {
                        list.list.ResourceBarrier(&[turn]);
                        wait_for_all(host, &list.list);
                    }
                    list.list.CopyBufferRegion(&to.buffer, at, &between, 0, len as u64);
                } else {
                    list.list.CopyBufferRegion(&to.buffer, at, buffer, offset, len as u64);
                    if isolated {
                        list.list.ResourceBarrier(&[transition(buffer, source, common)]);
                    }
                }
                STATS[2].fetch_add(1, Ordering::Relaxed);
            } else {
                let (buffer, offset, _) = scratch.as_ref().expect("CPU source has upload memory");
                if isolated {
                    list.list.ResourceBarrier(&[transition(&to.buffer, common, dest)]);
                }
                list.list.CopyBufferRegion(&to.buffer, at, buffer, *offset, len as u64);
            }
        }
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len as u64, Ordering::Relaxed);
        to.gpu_writes(list, dst as u64, len as u64);
        // SAFETY: the copy left its destination in COPY_DEST in the
        // isolated recording; the other path retains the existing drain.
        unsafe {
            if isolated {
                list.list.ResourceBarrier(&[transition(&to.buffer, dest, common)]);
            } else {
                wait_for_all(host, &list.list);
            }
        }
        let mut deferred = list.deferred();
        if let Some(source) = mapped {
            deferred.copy_leases.extend(source.leases);
        }
        let placed = Placed {
            dst,
            src,
            len,
            shadow: to,
            from: scratch.map(|s| s.2 as usize),
            cpu_stale,
            through: false,
        };
        if cpu_stale {
            if !placed.shadow.gpu_only() {
                deferred.copy_ranges.add(dst, dst + len);
            }
            if bvh_size_copy_enabled() {
                deferred.copy_sources.add(src, src + len);
            }
        }
        deferred.placed.note_copy(&placed);
        deferred.copies.push(Step::Placed(placed));
        deferred.title_written();
        list.changed_something();
        true
    }

    /// Snapshot source answers while preparing this execution. A placed
    /// copy uses them before the next recording reads its GPU destination.
    /// A readback capture uses the saved bytes once the GPU has finished.
    pub(super) fn copy_answers(&self, host: &Host) -> Option<CopyAnswers> {
        if !crate::dxr::has_active_tickets() {
            return None;
        }
        let mut patches = Vec::new();
        let mut sources = BTreeMap::new();
        {
            let deferred = self.deferred();
            let mapping = crate::watch::title_memory_reading();
            let answers = crate::dxr::copy_back_mapped(&mapping)?;
            for back in &deferred.copy_backs {
                let range = (back.src, back.target.len);
                sources.entry(range).or_insert_with(|| answers.source_patches(range.0, range.1));
            }
            for step in &deferred.copies {
                if let Step::Placed(p) = step
                    && p.cpu_stale
                {
                    let source = sources.entry((p.src, p.len)).or_insert_with(|| answers.source_patches(p.src, p.len));
                    patches.extend(source.iter().map(|patch| {
                        (p.shadow.buffer.clone(), p.shadow.offset(p.dst as u64) + patch.offset as u64, *patch)
                    }));
                }
            }
        }
        let epilogue = Self::answer_epilogue(host, patches);
        sources.retain(|_, patches| !patches.is_empty());
        (!sources.is_empty()).then_some(CopyAnswers { epilogue, sources })
    }

    fn answer_epilogue(
        host: &Host,
        patches: Vec<(ID3D12Resource, u64, crate::dxr::AnswerPatch)>,
    ) -> Option<HostList> {
        if patches.is_empty() {
            return None;
        }
        let list = host.new_list().unwrap_or_else(|e| fail(format_args!("no list for DXR answer copies: {e}")));
        let size = patches.iter().map(|(_, _, patch)| patch.bytes().len()).sum::<usize>();
        let (upload, data) = list.upload(host, size as u64)
            .unwrap_or_else(|| fail(format_args!("no upload memory for DXR answer copies")));
        let mut offset = 0;
        for (dst, at, patch) in patches {
            let bytes = patch.bytes();
            list.keep(&dst);
            // SAFETY: each patch fits its destination and its upload slice.
            // At the ExecuteCommandLists boundary the destination is COMMON.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), data.add(offset), bytes.len());
                list.list.CopyBufferRegion(&dst, at, &upload, offset as u64, bytes.len() as u64);
            }
            offset += bytes.len();
        }
        list.close();
        Some(list)
    }

    /// For a copy of `[src, src + len)` into a texture: a buffer (readable by
    /// copies) that holds what shaders wrote there, at this place of the list.
    /// `None` where shaders do not write it.
    pub(crate) fn place_source(&self, src: usize, len: usize) -> Option<ID3D12Resource> {
        if !on() {
            return None;
        }
        let host = host()?;
        let from = shaders_own(src, len, false)?;
        let between = self.between(host, len as u64)?;
        from.refresh(self, src as u64, len as u64);
        STATS[3].fetch_add(1, Ordering::Relaxed);
        // SAFETY: an open list; live buffers, ranges inside them.
        unsafe {
            wait_for_all(host, &self.list);
            self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
            self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            wait_for_all(host, &self.list);
        }
        Some(between)
    }

    /// A buffer on the card for this recording alone.
    fn between(&self, host: &Host, len: u64) -> Option<ID3D12Resource> {
        let size = uav_pool::bucket_size(len)?;
        let buffer = uav_pool::take_uav(host, size, false)?;
        name(&buffer, || "bytes between copies".into());
        self.deferred().between_uavs.push((buffer.clone(), size));
        Some(buffer)
    }

    /// Both scratch copy paths leave these buffers in COPY_SOURCE. Finish
    /// them in COMMON before the recording can enter the fence retire queue.
    pub(super) fn between_common(&self) {
        let barriers: Vec<_> = self.deferred().between_uavs.iter().map(|(buffer, _)| {
            transition(buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)
        }).collect();
        if !barriers.is_empty() {
            // SAFETY: an open list and live COPY_SOURCE buffers it owns.
            unsafe { self.list.ResourceBarrier(&barriers) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_live_at_their_copy_points_in_two_lists() {
        let _one = crate::watch::one_test_at_a_time();
        let Some(host) = host() else { return };
        let src = host.uav_buffer(8).unwrap();
        let (values, data) = host.upload_buffer(16).unwrap();
        let first = host.new_list().unwrap();
        let second = host.new_list().unwrap();
        let mut out = [0u64; 2];
        let dst = out.as_mut_ptr() as usize;
        let barrier = |list: &HostList, from, to| {
            // SAFETY: the open list and live GPU-local test buffer.
            unsafe { list.list.ResourceBarrier(&[transition(&src, from, to)]) };
        };
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESOURCE_STATE_COMMON as COMMON, D3D12_RESOURCE_STATE_COPY_DEST as DEST,
            D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE as SRV,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS as UAV,
        };
        // SAFETY: two in-bounds qwords of our upload buffer.
        unsafe {
            data.cast::<u64>().write(1);
            data.add(8).cast::<u64>().write(2);
        }
        barrier(&first, COMMON, DEST);
        // SAFETY: in-bounds copies on an open list.
        unsafe { first.list.CopyBufferRegion(&src, 0, &values, 0, 8) };
        barrier(&first, DEST, UAV);
        first.capture_buffer(dst, 8, 0, &src, 0, UAV);
        barrier(&first, UAV, DEST);
        unsafe { first.list.CopyBufferRegion(&src, 0, &values, 8, 8) };
        barrier(&first, DEST, COMMON);
        barrier(&second, COMMON, SRV);
        second.capture_buffer(dst + 8, 8, 0, &src, 0, SRV);
        barrier(&second, SRV, COMMON);
        first.close();
        second.close();
        assert_eq!(cut_for_copies(&[&first, &second]), None);
        host.execute(&[&first, &second]);
        assert_eq!(out, [1, 2]);
    }

    #[test]
    fn captures_follow_earlier_bottom_of_pipe_writes_in_both_landing_paths() {
        const TEST: &str = "host::place::tests::captures_follow_earlier_bottom_of_pipe_writes_in_both_landing_paths";
        const CHILD: &str = "VICTORY_TEST_CAPTURE_ORDER_CHILD";
        if std::env::var_os(CHILD).is_none() {
            for relay in ["0", "1"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST])
                    .env(CHILD, "1")
                    .env("VICTORY_LATE_WAIT", "3")
                    .env("VICTORY_COPIES_IN_PLACE", "1")
                    .env("VICTORY_BVH_SIZE_COPY", "1")
                    .env("VICTORY_INPLACE", "0")
                    .env("VICTORY_CARD_BUFFERS", "0")
                    .env_remove("VICTORY_GPU_TIMING")
                    .env("VICTORY_RELAY", relay)
                    .output().unwrap();
                assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
            }
            return;
        }
        let _one = crate::watch::one_test_at_a_time();
        let Some(host) = host() else { return };
        assert!(late());
        for async_landing in [false, true] {
            let (source, data) = host.upload_buffer(8).unwrap();
            // SAFETY: a live, mapped upload buffer for one qword.
            unsafe { data.cast::<u64>().write(2) };
            let first = host.new_list().unwrap();
            let second = host.new_list().unwrap();
            let mut out = 0u64;
            let dst = (&raw mut out).cast::<u8>();
            first.defer_write(dst, crate::queue::Written::Value(1), 8);
            second.capture_buffer(dst as usize, 8, 0, &source, 0, D3D12_RESOURCE_STATE_GENERIC_READ);
            first.close();
            second.close();
            assert_eq!(cut_for_copies(&[&first, &second]), Some(1));
            if async_landing {
                use crate::list::Detached;
                host.execute_late(vec![Detached::from_test(first), Detached::from_test(second)], vec![0, 1]);
                settle_now(WHY_SYNC);
            } else {
                host.execute(&[&first, &second]);
            }
            assert_eq!(out, 2, "async landing: {async_landing}");
            placed_copy_after_bottom_of_pipe(host, async_landing);
        }
    }

    fn placed_copy_after_bottom_of_pipe(host: &Host, async_landing: bool) {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
            System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile},
        };
        const VIEW: usize = 64 << 10;
        // SAFETY: the test owns both views of its pagefile-backed section.
        let (section, dest, alias) = unsafe {
            let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, VIEW as u32, std::ptr::null());
            assert!(!section.is_null());
            let dest = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, VIEW);
            let alias = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, VIEW);
            assert!(!dest.Value.is_null() && !alias.Value.is_null());
            (section, dest, alias)
        };
        let dst = dest.Value as usize;
        {
            let _mapping = crate::watch::title_memory_remapping();
            crate::inplace::title_memory_view(dst, VIEW, section as usize, 0);
            crate::inplace::title_memory_view(alias.Value as usize, VIEW, section as usize, 0);
        }
        let mut source_bytes = 0u64;
        let src = &raw mut source_bytes as u64;
        crate::shadow::register(0x2505, src, 8, false);
        crate::shadow::register(0x2506, dst as u64, 8, false);
        let source = crate::shadow::find(src, 8).unwrap();
        let dest_shadow = crate::shadow::find(dst as u64, 8).unwrap();
        assert!(!dest_shadow.in_place());
        for write_at in [dest.Value, alias.Value] {
            // SAFETY: both views are live, and the previous flight has landed.
            unsafe { dest.Value.cast::<u64>().write(0) };
            let first = host.new_list().unwrap();
            let second = host.new_list().unwrap();
            source.refresh(&first, src, 8);
            source.gpu_writes(&first, src, 8);
            let (upload, data) = first.upload(host, 8).unwrap();
            // SAFETY: live buffers and a closed submission boundary before
            // the isolated copy, where the source decays to COMMON.
            unsafe {
                data.cast::<u64>().write(2);
                first.list.CopyBufferRegion(&source.buffer, source.offset(src), &upload, 0, 8);
            }
            first.defer_write(write_at.cast(), crate::queue::Written::Value(1), 8);
            assert!(HostList::place_copy_in(dst, src as usize, 8, |separate| {
                assert!(separate);
                second.separate_copy_buffer_states();
                &second
            }));
            first.close();
            second.close();
            assert_eq!(cut_for_copies(&[&first, &second]), Some(1));
            if async_landing {
                use crate::list::Detached;
                host.execute_late(vec![Detached::from_test(first), Detached::from_test(second)], vec![0, 1]);
                settle_now(WHY_SYNC);
            } else {
                host.execute(&[&first, &second]);
            }
            // SAFETY: the submission has published into the live views.
            assert_eq!(unsafe { alias.Value.cast::<u64>().read() }, 2);
        }
        // A bottom-of-pipe write to S also has to land before the
        // consumer's preparation refreshes S. D never aliases S.
        for write_at in [dest.Value, alias.Value] {
            for capture in [false, true] {
                for separate_submissions in [false, true] {
                    let warm = host.new_list().unwrap();
                    source_bytes = 0;
                    // SAFETY: both views are live, and the prior run was waited for.
                    unsafe { dest.Value.cast::<u64>().write(1) };
                    dest_shadow.refresh(&warm, dst as u64, 8);
                    dest_shadow.gpu_writes(&warm, dst as u64, 8);
                    warm.close();
                    host.execute(&[&warm]);

                    let write = host.new_list().unwrap();
                    write.defer_write(write_at.cast(), crate::queue::Written::Value(2), 8);
                    write.close();
                    let copy = host.new_list().unwrap();
                    let mut captured = 0u64;
                    let target = if capture { &raw mut captured as usize } else { src as usize };
                    let recording = |separate: bool| {
                        assert!(separate);
                        copy.separate_copy_buffer_states();
                        &copy
                    };
                    assert!(if capture {
                        HostList::capture_copy(target, dst, 8, recording)
                    } else {
                        HostList::place_copy_in(target, dst, 8, recording)
                    });
                    copy.close();
                    assert_eq!(cut_for(&[&write, &copy]), Some(1));
                    if async_landing {
                        use crate::list::Detached;
                        if separate_submissions {
                            host.execute_late(vec![Detached::from_test(write)], vec![0]);
                            host.execute_late(vec![Detached::from_test(copy)], vec![0]);
                        } else {
                            host.execute_late(vec![Detached::from_test(write), Detached::from_test(copy)], vec![0, 1]);
                        }
                        settle_now(WHY_SYNC);
                    } else if separate_submissions {
                        host.execute(&[&write]);
                        host.execute(&[&copy]);
                    } else {
                        host.execute(&[&write, &copy]);
                    }
                    assert_eq!(if capture { captured } else { source_bytes }, 2);
                }
            }
        }
        crate::shadow::unregister(0x2505, src);
        crate::shadow::unregister(0x2506, dst as u64);
        let _mapping = crate::watch::title_memory_remapping();
        crate::inplace::views_gone(dst, VIEW);
        crate::inplace::views_gone(alias.Value as usize, VIEW);
        // SAFETY: no flight references the views and the test owns the handles.
        unsafe {
            assert_ne!(UnmapViewOfFile(dest), 0);
            assert_ne!(UnmapViewOfFile(alias), 0);
            assert_ne!(CloseHandle(section), 0);
        }
    }

    #[test]
    fn repeated_capture_lands_before_the_same_slice_is_reused() {
        use crate::list::Detached;
        let _one = crate::watch::one_test_at_a_time();
        let Some(host) = host() else { return };
        let (source, source_data) = host.shared_buffer(8).unwrap();
        let (upload, data) = host.upload_buffer(8).unwrap();
        // SAFETY: the CPU mappings are live and no GPU work has been sent.
        unsafe {
            source_data.cast::<u64>().write(1);
            data.cast::<u64>().write(2);
        }
        let mut out = 0u64;
        let capture = host.new_list().unwrap();
        let update = host.new_list().unwrap();
        capture.capture_buffer(&raw mut out as usize, 8, 0, &source, 0, D3D12_RESOURCE_STATE_COMMON);
        // SAFETY: source and upload are live; the COMMON buffer is promoted.
        unsafe { update.list.CopyBufferRegion(&source, 0, &upload, 0, 8) };
        capture.close();
        update.close();
        assert_eq!(cut_for_copies(&[&capture, &update]), None);
        assert_eq!(cut_for_copies(&[&capture, &update, &capture]), Some(2));
        host.execute_late(vec![Detached::from_test(capture), Detached::from_test(update)], vec![0, 1, 0]);
        assert_eq!(out, 2);
    }

    #[test]
    fn repeated_split_title_cuts_before_the_producer() {
        const TEST: &str = "host::place::tests::repeated_split_title_cuts_before_the_producer";
        const CHILD: &str = "VICTORY_TEST_REPEAT_SPLIT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env(CHILD, "1")
                .env("VICTORY_BVH_SIZE_COPY", "1")
                .env("VICTORY_COPIES_IN_PLACE", "1")
                .env("VICTORY_CARD_BUFFERS", "0")
                .env("VICTORY_INPLACE", "0")
                .env("VICTORY_LATE_WAIT", "3")
                .env_remove("VICTORY_GPU_TIMING")
                .output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
            return;
        }
        let _one = crate::watch::one_test_at_a_time();
        let Some(host) = host() else { return };
        let (mut source, mut update_bytes) = (0u64, 7u64);
        let src = &raw mut source as u64;
        let update_src = &raw mut update_bytes as u64;
        crate::shadow::register(0x2507, src, 8, false);
        let shadow = crate::shadow::find(src, 8).unwrap();
        for detach in [false, true] {
            let (mut dest, mut tail) = (0u64, 0u64);
            let title = crate::list::record_placed_copy_test(host, &shadow, &raw mut dest as usize, (&raw mut tail).cast());
            let update = crate::list::record_copy_memory_test(src, update_src, 8);
            let titles = [title, update, title];
            let runs = crate::list::host_runs(&titles);
            assert_eq!(runs.len(), 7);
            assert!(runs[1].has_captures());
            assert!(std::ptr::eq(runs[0], runs[4]));
            assert_eq!(cut_for(&runs), Some(3));
            assert_eq!(cut_for(&[runs[0], runs[1], runs[2], runs[4], runs[5], runs[6]]), Some(3));
            if detach {
                let (taken, order) = crate::list::detach(&titles);
                assert_eq!(order, [0, 1, 2, 3, 0, 1, 2]);
                host.execute_late(taken, order);
                settle_now(WHY_SYNC);
            } else {
                host.execute(&runs);
            }
            assert_eq!((dest, tail), (2, 3));
            for list in [title, update] {
                crate::object::release(list);
            }
        }
        crate::shadow::unregister(0x2507, src);
    }

    #[test]
    fn copy_memory_fallback_leaves_committed_destination_when_source_is_reserved() {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        const TEST: &str = "host::place::tests::copy_memory_fallback_leaves_committed_destination_when_source_is_reserved";
        const CHILD: &str = "VICTORY_TEST_COMMITTED_COPY_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env(CHILD, "1")
                .env("VICTORY_BVH_SIZE_COPY", "0")
                .env("VICTORY_COPIES_IN_PLACE", "0")
                .output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
            return;
        }
        let _one = crate::watch::one_test_at_a_time();
        let Some(host) = host() else { return };
        assert!(!bvh_size_copy_enabled() && !on());
        // SAFETY: a new reservation owned by the test, deliberately uncommitted.
        let src = unsafe { VirtualAlloc(std::ptr::null(), 4096, MEM_RESERVE, PAGE_READWRITE) };
        assert!(!src.is_null());
        let sentinel = [0x5au8; 24];
        let mut destination = sentinel;
        let title = crate::list::record_copy_memory_test(destination.as_mut_ptr() as u64, src as u64, 24);
        host.execute(&crate::list::host_runs(&[title]));
        assert_eq!(destination, sentinel);
        crate::object::release(title);
        // SAFETY: the copy completed and the test still owns the reservation.
        assert_ne!(unsafe { VirtualFree(src, 0, MEM_RELEASE) }, 0);
    }

    #[test]
    fn a_later_list_touches_a_partially_overlapping_physical_alias() {
        let _one = crate::watch::one_test_at_a_time();
        let Some(host) = host() else { return };
        let first = host.new_list().unwrap();
        let reader = host.new_list().unwrap();
        let other = host.new_list().unwrap();
        const VIEW: usize = 64 << 10;
        let (dst, alias, section) = (0x37_0590_0000, 0x37_05a0_0000, 0xb765);
        {
            let _mapping = crate::watch::title_memory_remapping();
            crate::inplace::title_memory_view(dst, 2 * VIEW, section, 0);
            crate::inplace::title_memory_view(alias, VIEW, section, VIEW as u64);
        }
        first.deferred().copy_ranges.add(dst + VIEW + 4, dst + VIEW + 12);
        reader.defer_host_read(alias + 8, 8, || {});
        other.defer_host_read(alias + 12, 8, || {});
        let mut flying = CopyRanges::default();
        flying.extend(&first.deferred().copy_ranges);
        assert!(needs_landing(&reader, &flying));
        assert!(!needs_landing(&other, &flying));
        assert_eq!(cut_for_copies(&[&first, &reader]), Some(1));
        assert_eq!(cut_for_copies(&[&first, &other]), None);

        let capture = host.new_list().unwrap();
        let (upload, _) = host.upload_buffer(8).unwrap();
        capture.capture_buffer(0x10000, 8, dst + VIEW + 4, &upload, 0, D3D12_RESOURCE_STATE_GENERIC_READ);
        let alias_write = host.new_list().unwrap();
        alias_write.defer_committed_copy((alias + 8) as *mut u8, 0x20000 as *const u8, 8);
        let next_to_source = host.new_list().unwrap();
        next_to_source.defer_copy((alias + 12) as *mut u8, 0x20000 as *const u8, 8);
        assert_eq!(cut_for_copies(&[&capture, &reader]), None);
        assert_eq!(cut_for_copies(&[&capture, &alias_write]), Some(1));
        assert_eq!(cut_for_copies(&[&capture, &next_to_source]), None);
        let _mapping = crate::watch::title_memory_remapping();
        crate::inplace::views_gone(dst, 2 * VIEW);
        crate::inplace::views_gone(alias, VIEW);
    }

    #[test]
    fn only_cpu_dependencies_cut_a_submission_after_capture() {
        let _one = crate::watch::one_test_at_a_time();
        let Some(host) = host() else { return };
        let first = host.new_list().unwrap();
        let independent = host.new_list().unwrap();
        let reader = host.new_list().unwrap();
        let writer = host.new_list().unwrap();
        first.deferred().copy_ranges.add(0x10000, 0x10008);
        first.deferred().copy_sources.add(0x20000, 0x20008);
        independent.defer_host_read(0x10008, 8, || {});
        reader.defer_host_read(0x10007, 8, || {});
        writer.defer_copy(0x20004 as *mut u8, 0x30000 as *const u8, 8);
        assert_eq!(cut_for_copies(&[&first, &independent, &reader]), Some(2));
        assert_eq!(cut_for_copies(&[&reader, &first, &independent]), None);
        assert_eq!(cut_for_copies(&[&first, &writer]), Some(1));
        assert_eq!(cut_for_copies(&[&writer, &first]), None);
    }

    #[test]
    fn stale_placed_copy_has_no_cpu_mirror_or_fill_redirect() {
        let _one = crate::watch::one_test_at_a_time();
        let Some(host) = host() else { return };
        let mut row = [1u64, 2, 3];
        let at = row.as_mut_ptr() as u64;
        let resource = 0x2502;
        crate::shadow::register(resource, at, 24, false);
        let Some(shadow) = crate::shadow::find(at, 24) else {
            crate::shadow::unregister(resource, at);
            return;
        };
        let first = host.new_list().unwrap();
        let copy_list = host.new_list().unwrap();
        shadow.gpu_writes(&first, at, 8);
        assert!(shadow.written());

        let dst = at as usize + 8;
        copy_list.deferred().placed.copied(dst, at as usize, 8);
        assert!(HostList::place_copy_in(dst, at as usize, 8, |separate| {
            assert!(separate);
            copy_list.separate_copy_buffer_states();
            &copy_list
        }));
        {
            let deferred = copy_list.deferred();
            assert_eq!(deferred.placed.from(dst, 8), None);
            let Some(Step::Placed(copy)) = deferred.copies.last() else {
                panic!("a placed copy was expected");
            };
            assert!(copy.prepare(true).is_none());
            assert!(matches!(copy.waits(&[]), Waits::ForReaders));
        }
        let reader = host.new_list().unwrap();
        reader.defer_host_read(dst, 8, || {});
        assert_eq!(cut_for_copies(&[&copy_list, &reader]), Some(1));
        assert_eq!(row[1], 2);
        crate::shadow::unregister(resource, at);
    }

    #[test]
    fn remap_retires_existing_capture_target_at_the_same_address() {
        let _one = crate::watch::one_test_at_a_time();
        let mut out = [0u8; 8];
        let at = out.as_mut_ptr() as usize;
        let old = Target::new(at, out.len());
        assert!(!old.retired.load(Ordering::Acquire));
        retire_targets(at, at + out.len());
        let new = Target::new(at, out.len());
        assert!(old.retired.load(Ordering::Acquire));
        assert!(!new.retired.load(Ordering::Acquire));
    }

    #[test]
    fn capture_writes_a_software_page_before_its_first_native_fault() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        const TEST: &str = "host::place::tests::capture_writes_a_software_page_before_its_first_native_fault";
        const CHILD: &str = "VICTORY_TEST_SOFT_CAPTURE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // The software-table hooks are installed once per process.
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env(CHILD, "1")
                .output().unwrap();
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stdout));
            return;
        }
        let _one = crate::watch::one_test_at_a_time();
        const PAGE: usize = 64 << 10;
        static PAGE_BYTES: Mutex<(usize, [u8; 8])> = Mutex::new((0, [0; 8]));
        crate::soft::use_soft_pages(crate::soft::SoftHooks {
            read_write: |at, host, len, write| {
                let mut page = PAGE_BYTES.lock().unwrap();
                if at != page.0 || len > page.1.len() {
                    return false;
                }
                // SAFETY: the caller supplies `len` bytes, at most eight,
                // and the table owns the disjoint backing bytes.
                unsafe {
                    if write {
                        std::ptr::copy_nonoverlapping(host, page.1.as_mut_ptr(), len);
                    } else {
                        std::ptr::copy_nonoverlapping(page.1.as_ptr(), host, len);
                    }
                }
                true
            },
            fault: |_, _, _| false,
        });
        // SAFETY: only the first page in this reservation is committed.
        let base = unsafe { VirtualAlloc(std::ptr::null(), 2 * PAGE, MEM_RESERVE, PAGE_READWRITE) };
        assert!(!base.is_null());
        assert_eq!(unsafe { VirtualAlloc(base, PAGE, MEM_COMMIT, PAGE_READWRITE) }, base);
        let at = base as usize + PAGE;
        {
            let _mapping = crate::watch::title_memory_remapping();
            PAGE_BYTES.lock().unwrap().0 = at;
            crate::soft::title_memory_soft(at, PAGE, true);
        }
        assert!(!crate::soft::title_memory_there(at, 8));
        {
            let _mapping = crate::watch::title_memory_reading();
            assert!(crate::soft::capture_target_there(at - 4, 8));
            assert_eq!(publish_back(at - 4, &[1; 8], None), 8);
            // SAFETY: the native part of the range is committed.
            assert_eq!(unsafe { ((at - 4) as *const u32).read() }, 0x0101_0101);
            assert_eq!(PAGE_BYTES.lock().unwrap().1, [1, 1, 1, 1, 0, 0, 0, 0]);
            assert_eq!(publish_back(at, &[2; 8], None), 8);
        }
        assert_eq!(PAGE_BYTES.lock().unwrap().1, [2; 8]);
        if let Some(host) = host() {
            let (source, data) = host.upload_buffer(8).unwrap();
            // SAFETY: a live upload mapping of eight bytes.
            unsafe { data.write_bytes(3, 8) };
            let capture = host.new_list().unwrap();
            capture.capture_buffer(at, 8, 0, &source, 0, D3D12_RESOURCE_STATE_GENERIC_READ);
            capture.close();
            host.execute(&[&capture]);
            assert_eq!(PAGE_BYTES.lock().unwrap().1, [3; 8]);
        }
        assert!(!crate::soft::title_memory_there(at, 8));
        let _mapping = crate::watch::title_memory_remapping();
        crate::soft::title_memory_soft(at, PAGE, false);
        // SAFETY: the software mapping is gone and the test owns the reservation.
        assert_ne!(unsafe { VirtualFree(base, 0, MEM_RELEASE) }, 0);
    }

    #[test]
    fn a_reserved_capture_target_can_land_after_commit_and_retires_on_decommit() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        const TEST: &str = "host::place::tests::a_reserved_capture_target_can_land_after_commit_and_retires_on_decommit";
        const CHILD: &str = "VICTORY_TEST_CAPTURE_TARGET_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env(CHILD, "1")
                .env("VICTORY_BVH_SIZE_COPY", "1")
                .output().unwrap();
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stdout));
            return;
        }
        let _one = crate::watch::one_test_at_a_time();
        let Some(host) = host() else { return };
        let (source, data) = host.upload_buffer(8).unwrap();
        let capture = host.new_list().unwrap();
        // SAFETY: the test owns the reservation until VirtualFree.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), 4096, MEM_RESERVE, PAGE_READWRITE);
            assert!(!page.is_null());
            data.cast::<u64>().write(0x1234);
            capture.capture_buffer(page as usize, 8, 0, &source, 0, D3D12_RESOURCE_STATE_GENERIC_READ);
            capture.close();
            assert!(!crate::soft::capture_target_there(page as usize, 8));
            assert_eq!(VirtualAlloc(page, 4096, MEM_COMMIT, PAGE_READWRITE), page);
            crate::watch::title_memory_allocated(page as usize, 4096);
            host.execute(&[&capture]);
            assert_eq!(page.cast::<u64>().read(), 0x1234);

            // An unaligned decommit retires captures anywhere on that page.
            assert_ne!(crate::watch::title_virtual_free(page as usize + 16, 1, MEM_DECOMMIT), 0);
            assert_eq!(VirtualAlloc(page, 4096, MEM_COMMIT, PAGE_READWRITE), page);
            crate::watch::title_memory_allocated(page as usize, 4096);
            host.execute(&[&capture]);
            assert_eq!(page.cast::<u64>().read(), 0);
            assert_ne!(VirtualFree(page, 0, MEM_RELEASE), 0);
        }
    }

    #[test]
    fn landing_fault_checks_even_in_plain_copy_mode() {
        #[cfg(feature = "diagnostics")]
        {
            if std::env::var("VICTORY_COPY_MODE").as_deref() != Ok("plain") {
                let result = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "host::place::tests::landing_fault_checks_even_in_plain_copy_mode"])
                    .env("VICTORY_COPY_MODE", "plain")
                    .output()
                    .unwrap();
                assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stdout));
                return;
            }
            assert_eq!(crate::copystat::mode(), 1);
        }
        let mut title = [1u8, 2, 3, 4, 5, 6];
        let dst = title.as_mut_ptr() as usize + 1;
        let from: [u8; 4] = title[..4].try_into().unwrap();
        assert_eq!(publish_span(dst, &from, &mut [0; LATE_MOST]), from.len());
        assert_eq!(title, [1, 1, 2, 3, 4, 6]);
        assert_eq!(publish_span(1, &from, &mut [0; LATE_MOST]), 0);
    }

    /// Copies at their place, copies on the CPU and fills in random order
    /// over a small memory: what a fill takes is what stands where it asks.
    /// `told`: whether the copies' list is told of what is written.
    /// How many fills took a copy's source, and how many of them wrong.
    fn fills_and_copies(told: bool) -> (usize, usize) {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as usize % n
        };
        let (mut taken, mut wrong) = (0, 0);
        for _ in 0..20000 {
            let mut memory: Vec<u32> = (0..256).map(|i| i as u32).collect();
            let mut sources = Sources::default();
            for _ in 0..12 {
                let n = 1 + next(24);
                let (a, b) = (next(256 - n), next(256 - n));
                match next(4) {
                    0 | 1 if !meet(a, n, b, n) => {
                        memory.copy_within(b..b + n, a);
                        sources.copied(a, b, n);
                    }
                    2 => {
                        (a..a + n).for_each(|k| memory[k] = 1000 + next(1000) as u32);
                        if told {
                            sources.written(a, n);
                        }
                    }
                    _ => {
                        if let Some(from) = sources.from(a, n) {
                            taken += 1;
                            wrong += usize::from(memory[from..from + n] != memory[a..a + n]);
                        }
                    }
                }
            }
        }
        (taken, wrong)
    }

    #[test]
    fn a_fill_out_of_a_copys_source_has_the_copys_bytes() {
        let (taken, wrong) = fills_and_copies(true);
        assert!(taken > 300, "{taken}");
        assert_eq!(wrong, 0);
        // The control: not told of what is written, it goes wrong.
        assert!(fills_and_copies(false).1 > 10);
    }

    #[test]
    fn only_a_fill_of_one_copys_bytes_goes_through_it() {
        let mut s = Sources::default();
        assert_eq!(s.from(0x1000, 0x10), None);
        s.copied(0x1000, 0x8000, 0x100);
        assert_eq!(s.from(0x1000, 0x100), Some(0x8000));
        assert_eq!(s.from(0x1010, 0x20), Some(0x8010));
        assert_eq!(s.from(0x10f0, 0x20), None, "half of it");
        assert_eq!(s.from(0x0ff0, 0x20), None);
        // Two copies side by side: a fill over both is neither's.
        s.copied(0x1100, 0x9000, 0x100);
        assert_eq!(s.from(0x10f0, 0x20), None);
        // A copy of a copy: the first one's source.
        s.copied(0x2000, 0x1020, 0x10);
        assert_eq!(s.from(0x2000, 0x10), Some(0x8020));
        // The source of it written: only what was copied before is known.
        s.written(0x8020, 4);
        assert_eq!((s.from(0x1000, 0x10), s.from(0x2000, 0x10)), (None, None));
        assert_eq!(s.from(0x1100, 0x10), Some(0x9000));
        s.clear();
        assert_eq!(s.from(0x1100, 0x10), None);
        // Onto itself: not kept.
        s.copied(0x3000, 0x3080, 0x100);
        assert_eq!(s.from(0x3000, 0x10), None);
    }

    /// What copies with two sides cost to make (ignored: a measurement for
    /// `VICTORY_CARD_ALL`): buffers of 64 KiB on the card and in the PC's
    /// memory.
    #[test]
    #[ignore]
    fn small_buffers_cost() {
        let Some(host) = super::host() else {
            return;
        };
        const N: usize = 1000;
        let used = || host.video_memory().map_or(0, |m| m[1] >> 20);
        let before = used();
        let t = std::time::Instant::now();
        let card: Vec<_> = (0..N).map(|_| host.uav_buffer(1 << 16)).collect();
        let card_us = t.elapsed().as_micros() as f64 / N as f64;
        let after = used();
        let t = std::time::Instant::now();
        let pc: Vec<_> = (0..N).map(|_| host.shared_buffer(1 << 16)).collect();
        let pc_us = t.elapsed().as_micros() as f64 / N as f64;
        println!(
            "{N} buffers of 64 KiB: on the card {card_us:.0} us each, {} MB of its memory; in the PC's memory {pc_us:.0} us each",
            after.saturating_sub(before)
        );
        drop((card, pc));
    }
}
