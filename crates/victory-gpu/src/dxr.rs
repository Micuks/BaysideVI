// SPDX-License-Identifier: GPL-3.0-or-later
// Adapted from ScarlettPort.

//! Watches the title's acceleration-structure builder so the compacted
//! size it asks for is present when the title reads it.
//!
//! The title writes a compacted-size query into a batched build element,
//! reads the answer slot a frame or two later and copies the structure into
//! memory of that size. The builder's own compute program stores the answer
//! on the card after the call has returned, so the title can read the slot
//! before it holds this structure's size and copy over its neighbours.
//!
//! With `VICTORY_BVH_SIZE_ANSWER` (on unless `0`, and with the builder's
//! stages enabled), the two builder methods involved are wrapped without
//! changing what the builder runs. The prebuild wrapper observes stream
//! usage. For a streamless build, the live builder's current maximum
//! result size is written into compacted-size slots
//! with a live, writable shadow-backed destination. Later stores from the
//! builder are masked by [`CopyBack::keep_answers`] until reuse or teardown.
//!
//! `VICTORY_BVH_SIZE_ANSWER=0` binds the builder's own methods and leaves
//! its stores alone.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{RwLock, RwLockReadGuard};
#[cfg(test)]
use std::sync::Mutex;

/// `VICTORY_BVH_SIZE_ANSWER`'s meaning: on unless `0`.
fn parse_answers(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim() != "0")
}

/// Whether compacted sizes are answered at the builder's call.
fn answers() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        parse_answers(std::env::var("VICTORY_BVH_SIZE_ANSWER").ok().as_deref())
            && crate::pipeline::builder_allowed()
            && placement_allows_answers(crate::inplace::level(), crate::port::on())
    })
}

fn placement_allows_answers(in_place: u8, port_constants: bool) -> bool {
    shadow_only(false, in_place, port_constants) || shadow_only(true, in_place, port_constants)
}

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC`, as the title
/// passes it (48 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BuildDesc {
    dest: u64,
    inputs: Inputs,
    /// A refit or update's source structure (0 for a build).
    source: u64,
    scratch: u64,
}

/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS` (24 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Inputs {
    top: bool,
    flags: u32,
    /// Instances, or geometry descs.
    count: u32,
    /// The descs are an array of pointers (`DescsLayout` 1), else an array.
    pointers: bool,
    descs: u64,
}

/// `D3D12_RAYTRACING_GEOMETRY_DESC` (56 bytes).
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
enum Geometry {
    Triangles {
        flags: u32,
        transform: u64,
        index_format: u32,
        vertex_format: u32,
        indices: u32,
        vertices: u32,
        index_buffer: u64,
        vertex_buffer: u64,
        vertex_stride: u64,
    },
    Boxes {
        flags: u32,
        count: u64,
        boxes: u64,
        stride: u64,
    },
}

/// One element of the batched build's array: the standard desc, at 48 the
/// number of postbuild-info descs, and at 56 their address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Element {
    desc: Option<BuildDesc>,
    postbuilds: u32,
    postbuild_descs: u64,
    extension: [u64; 2],
}

const BUILD_DESC_BYTES: usize = 48;
const INPUTS_BYTES: usize = 24;
const GEOMETRY_DESC_BYTES: usize = 56;
const ELEMENT_BYTES: usize = 80;
const POSTBUILD_DESC_BYTES: usize = 16;
/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE`.
const COMPACTED_SIZE: u32 = 0;
const PERFORM_UPDATE: u32 = 0x20;

fn dword(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn qword(bytes: &[u8], at: usize) -> u64 {
    u64::from(dword(bytes, at)) | u64::from(dword(bytes, at + 4)) << 32
}

impl BuildDesc {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < BUILD_DESC_BYTES {
            return None;
        }
        Some(Self {
            dest: qword(bytes, 0),
            inputs: Inputs::parse(&bytes[8..])?,
            source: qword(bytes, 32),
            scratch: qword(bytes, 40),
        })
    }

    fn plausible(&self) -> bool {
        let address = |a: u64| a != 0 && a < 1 << 40 && a.is_multiple_of(256);
        address(self.dest)
            && self.inputs.flags < 0x100
            && self.inputs.count < 1 << 24
            && (self.inputs.count == 0 || self.inputs.descs != 0)
            && (self.source == 0 || address(self.source))
            && (self.inputs.flags & PERFORM_UPDATE == 0 || self.source != 0)
    }
}

impl Inputs {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < INPUTS_BYTES {
            return None;
        }
        let (kind, layout) = (dword(bytes, 0), dword(bytes, 12));
        if kind > 1 || layout > 1 {
            return None;
        }
        Some(Self {
            top: kind == 0,
            flags: dword(bytes, 4),
            count: dword(bytes, 8),
            pointers: layout == 1,
            descs: qword(bytes, 16),
        })
    }
}

impl Geometry {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < GEOMETRY_DESC_BYTES {
            return None;
        }
        let flags = dword(bytes, 4);
        match dword(bytes, 0) {
            0 => Some(Self::Triangles {
                flags,
                transform: qword(bytes, 8),
                index_format: dword(bytes, 16),
                vertex_format: dword(bytes, 20),
                indices: dword(bytes, 24),
                vertices: dword(bytes, 28),
                index_buffer: qword(bytes, 32),
                vertex_buffer: qword(bytes, 40),
                vertex_stride: qword(bytes, 48),
            }),
            1 => Some(Self::Boxes {
                flags,
                count: qword(bytes, 8),
                boxes: qword(bytes, 16),
                stride: qword(bytes, 24),
            }),
            _ => None,
        }
    }

    fn native_words(self) -> [u64; GEOMETRY_DESC_BYTES / 8] {
        let pair = |lo: u32, hi: u32| u64::from(lo) | (u64::from(hi) << 32);
        match self {
            Self::Triangles {
                flags,
                transform,
                index_format,
                vertex_format,
                indices,
                vertices,
                index_buffer,
                vertex_buffer,
                vertex_stride,
            } => [
                pair(0, flags),
                transform,
                pair(index_format, vertex_format),
                pair(indices, vertices),
                index_buffer,
                vertex_buffer,
                vertex_stride,
            ],
            Self::Boxes {
                flags,
                count,
                boxes,
                stride,
            } => [pair(1, flags), count, boxes, stride, 0, 0, 0],
        }
    }
}

impl Element {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < ELEMENT_BYTES {
            return None;
        }
        Some(Self {
            desc: BuildDesc::parse(bytes),
            postbuilds: dword(bytes, 48),
            postbuild_descs: qword(bytes, 56),
            extension: [qword(bytes, 64), qword(bytes, 72)],
        })
    }

    fn has_streamless_layout(&self) -> bool {
        self.extension == [0; 2]
    }
}

/// Snapshot title CPU memory through the host's fault-checked reader.
fn title_bytes(at: u64, len: usize) -> Option<Vec<u8>> {
    let at = usize::try_from(at).ok()?;
    if at == 0 || len == 0 {
        return None;
    }
    at.checked_add(len)?;
    let mut bytes = vec![0; len];
    crate::host::read_into(at as *const u8, &mut bytes).then_some(bytes)
}

/// The geometry descs of bottom-level `inputs`, all or none.
fn geometries(inputs: &Inputs) -> Option<Vec<Geometry>> {
    if inputs.top {
        return Some(Vec::new());
    }
    let n = inputs.count as usize;
    if n == 0 || n > 4096 {
        return None;
    }
    if inputs.pointers {
        let pointers = title_bytes(inputs.descs, 8 * n)?;
        (0..n)
            .map(|k| Geometry::parse(&title_bytes(qword(&pointers, 8 * k), GEOMETRY_DESC_BYTES)?))
            .collect()
    } else {
        title_bytes(inputs.descs, GEOMETRY_DESC_BYTES * n)?
            .chunks_exact(GEOMETRY_DESC_BYTES)
            .map(Geometry::parse)
            .collect()
    }
}

/// The batched stream layout is opaque. Evidence for streamless sizing is
/// monotonic: observing a non-null stream permanently invalidates it.
/// The read side pins that evidence through publication of a new answer.
const STREAMLESS: u8 = 1;
const STREAMED: u8 = 2;
static STREAMS: RwLock<u8> = RwLock::new(0);

fn streams() -> RwLockReadGuard<'static, u8> {
    STREAMS.read().unwrap_or_else(|e| e.into_inner())
}

type Prebuild = unsafe extern "system" fn(*mut c_void, *const c_void, *const c_void, *mut u64);

/// The real builder methods, where the title's imports pointed.
static REAL: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
const BATCHED: usize = 0;
const PREBUILD: usize = 1;

/// `XboxBvhBuilder::GetRaytracingAccelerationStructurePrebuildInfo`: the
/// sizes the builder says a structure and its scratch memory need.
extern "system" fn prebuild(
    this: *mut c_void,
    inputs: *const c_void,
    stream: *const c_void,
    info: *mut u64,
) {
    let real = REAL[PREBUILD].load(Ordering::Acquire);
    if real == 0 {
        return;
    }
    // SAFETY: the builder's method, with the title's arguments.
    let real: Prebuild = unsafe { std::mem::transmute(real) };
    let streamed = if stream.is_null() {
        STREAMLESS
    } else {
        STREAMED
    };
    *STREAMS.write().unwrap_or_else(|e| e.into_inner()) |= streamed;
    // SAFETY: these are the native call's original arguments.
    unsafe { real(this, inputs, stream, info) };
}

/// Ask the live builder on this call. The DLL can reuse a builder address
/// after destruction, so a prebuild result cannot be reused across calls.
fn max_size(this: *mut c_void, element: &Element) -> Option<u64> {
    if !element.has_streamless_layout() || *streams() != STREAMLESS {
        return None;
    }
    let desc = element.desc.filter(BuildDesc::plausible)?;
    let inputs = &desc.inputs;
    let geometries = geometries(inputs)?;
    let real = REAL[PREBUILD].load(Ordering::Acquire);
    if real == 0 || *streams() != STREAMLESS {
        return None;
    }

    // The extra prebuild call gets owned, aligned CPU descriptions. Only a
    // TLAS's instance address is a GPU address and stays as supplied.
    let raw: Vec<_> = geometries.into_iter().map(Geometry::native_words).collect();
    let pointers: Vec<_> = if inputs.pointers {
        raw.iter().map(|g| g.as_ptr()).collect()
    } else {
        Vec::new()
    };
    let descs = if inputs.top {
        inputs.descs
    } else if inputs.pointers {
        pointers.as_ptr() as u64
    } else {
        raw.as_ptr() as u64
    };
    let raw_inputs = [
        u64::from(!inputs.top) | (u64::from(inputs.flags) << 32),
        u64::from(inputs.count) | (u64::from(inputs.pointers) << 32),
        descs,
    ];
    let mut info = [0u64; 3];
    // SAFETY: the bound method, a live builder on its calling thread, and
    // the local input and output descriptions of the native layout.
    unsafe {
        let real: Prebuild = std::mem::transmute(real);
        real(
            this,
            raw_inputs.as_ptr().cast(),
            std::ptr::null(),
            info.as_mut_ptr(),
        );
    }
    (*streams() == STREAMLESS && valid_size(info[0])).then_some(info[0])
}

fn valid_size(size: u64) -> bool {
    size != 0 && size < 1 << 32
}

const ANSWER_BYTES: usize = size_of::<u64>();
/// The title uses a ring of slots in a small buffer.
const SLOTS_MOST: usize = 1 << 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backing {
    Buffer(usize),
    Section(usize, u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ticket {
    at: usize,
    generation: u64,
    backing: Backing,
}

struct Slots {
    active: BTreeMap<usize, Ticket>,
    aliases: BTreeMap<(usize, u64), usize>,
    next: u64,
    retired: u64,
    opaque_batches: usize,
}

static SLOTS: RwLock<Slots> = RwLock::new(Slots {
    active: BTreeMap::new(),
    aliases: BTreeMap::new(),
    next: 0,
    retired: 0,
    opaque_batches: 0,
});
static ACTIVE_TICKETS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn has_active_tickets() -> bool {
    ACTIVE_TICKETS.load(Ordering::Acquire) != 0
}

impl Slots {
    fn hold(&mut self, at: usize, backing: Backing) -> Option<Ticket> {
        if self.opaque_batches != 0 || self.active.len() >= SLOTS_MOST {
            return None;
        }
        self.next = self.next.checked_add(1)?;
        let ticket = Ticket {
            at,
            generation: self.next,
            backing,
        };
        if self.active.insert(at, ticket).is_some() {
            self.retired += 1;
        }
        if let Backing::Section(section, offset) = backing {
            self.aliases.insert((section, offset), at);
        }
        ACTIVE_TICKETS.store(self.active.len(), Ordering::Release);
        Some(ticket)
    }

    fn contains(&self, ticket: Ticket) -> bool {
        self.active.get(&ticket.at) == Some(&ticket)
    }

    fn remove(&mut self, at: usize) {
        let removed = self.active.remove(&at);
        self.retired += u64::from(removed.is_some());
        if let Some(Ticket {
            backing: Backing::Section(section, offset),
            ..
        }) = removed
        {
            self.aliases.remove(&(section, offset));
        }
        ACTIVE_TICKETS.store(self.active.len(), Ordering::Release);
    }

    fn release(&mut self, ticket: Ticket) {
        if self.contains(ticket) {
            self.remove(ticket.at);
        }
    }

    fn clear(&mut self) {
        self.retired += self.active.len() as u64;
        self.active.clear();
        self.aliases.clear();
        ACTIVE_TICKETS.store(0, Ordering::Release);
    }

    /// Answer ranges intersecting `[at, end)` at their original addresses.
    fn overlapping(&self, at: usize, end: usize) -> impl Iterator<Item = (&usize, &Ticket)> {
        self.active.range(at.saturating_sub(ANSWER_BYTES - 1)..end)
    }

    /// The same check by backing offset, independent of the view used.
    fn in_section(
        &self,
        section: usize,
        from: u64,
        to: u64,
    ) -> impl Iterator<Item = (&(usize, u64), &usize)> {
        self.aliases
            .range((section, from.saturating_sub(ANSWER_BYTES as u64 - 1))..(section, to))
    }

    /// A new output replaces every answer it overlaps, including through
    /// an alias. The virtual check still applies if the new output cannot
    /// be resolved to a valid writable allocation.
    fn invalidate(&mut self, at: usize, end: usize) {
        let mut gone: Vec<_> = self.overlapping(at, end).map(|(&at, _)| at).collect();
        if !self.aliases.is_empty() {
            crate::inplace::view_spans(at, end, |from, to, section, offset| {
                gone.extend(
                    self.in_section(section, offset, offset + (to - from) as u64)
                        .map(|(_, &at)| at),
                );
            });
        }
        for at in gone {
            self.remove(at);
        }
    }

    fn retire_range(&mut self, at: usize, end: usize) {
        let gone: Vec<_> = self.overlapping(at, end).map(|(&at, _)| at).collect();
        for at in gone {
            self.remove(at);
        }
    }

    fn retire_buffer(&mut self, resource: usize, at: usize, end: usize) {
        let gone: Vec<_> = self
            .overlapping(at, end)
            .filter(|(_, ticket)| ticket.backing == Backing::Buffer(resource))
            .map(|(&at, _)| at)
            .collect();
        for at in gone {
            self.remove(at);
        }
    }

    fn retire_section(&mut self, section: usize) {
        let gone: Vec<_> = self
            .aliases
            .range((section, 0)..=(section, u64::MAX))
            .map(|(_, &at)| at)
            .collect();
        for at in gone {
            self.remove(at);
        }
    }
}

fn slots_write() -> std::sync::RwLockWriteGuard<'static, Slots> {
    SLOTS.write().unwrap_or_else(|e| e.into_inner())
}

/// Drops tickets owned by the views leaving this address range. Aliases
/// that stay mapped keep the tickets they themselves own.
pub(crate) fn memory_changed(at: usize, len: usize) {
    if has_active_tickets() && len != 0 {
        slots_write().retire_range(at, at.saturating_add(len));
    }
}

pub(crate) fn buffer_released(resource: usize, at: usize, end: usize) {
    if has_active_tickets() {
        slots_write().retire_buffer(resource, at, end);
    }
}

pub(crate) fn section_released(section: usize) {
    if has_active_tickets() {
        slots_write().retire_section(section);
    }
}

/// The title's VirtualFree must hold off destination resolution and stores
/// until the actual free has finished, as with physical remaps.
pub(crate) fn title_memory_freeing() -> Option<crate::watch::Remapping> {
    answers().then(crate::watch::title_memory_remapping)
}

#[cfg(test)]
static TEST_LOCK: Mutex<()> = Mutex::new(());

/// Copy-back holds the slots lock through the actual store. While tickets
/// exist it also pins the mapping so aliases remain stable and retries of
/// a store never wait on a remap that needs the slots lock. The lock order
/// is mapping, buffer registry (for private writes), then slots. The builder
/// is called outside these locks.
pub(crate) struct CopyBack {
    slots: RwLockReadGuard<'static, Slots>,
    mapping: Option<crate::watch::Reading>,
}

#[derive(Clone, Copy)]
pub(crate) struct AnswerPatch {
    pub(crate) offset: usize,
    bytes: [u8; ANSWER_BYTES],
    len: usize,
}

impl AnswerPatch {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

pub(crate) fn copy_back() -> Option<CopyBack> {
    answers().then(CopyBack::lock)
}

/// The caller already holds the mapping lock. Take only the ticket lock,
/// in the same mapping-before-tickets order as answer publication.
pub(crate) fn copy_back_mapped(_mapping: &crate::watch::Reading) -> Option<CopyBack> {
    answers().then(|| CopyBack {
        slots: SLOTS.read().unwrap_or_else(|e| e.into_inner()),
        mapping: None,
    })
}

impl CopyBack {
    fn lock() -> Self {
        let read = || SLOTS.read().unwrap_or_else(|e| e.into_inner());
        // With nothing tracked, a new remap does not take the slots lock.
        // An existing remap may still need it if it saw a ticket before
        // the last one was cleared. Do not hold SLOTS through that wait.
        if !has_active_tickets() {
            let slots = read();
            if !has_active_tickets() && crate::watch::changes().is_multiple_of(2) {
                // The first write must still serialize with this store.
                return Self {
                    slots,
                    mapping: None,
                };
            }
        }
        let mapping = crate::watch::title_memory_reading();
        Self {
            slots: read(),
            mapping: Some(mapping),
        }
    }

    pub(crate) fn pins_mapping(&self) -> bool {
        self.mapping.is_some()
    }

    fn answer_ranges(&self, first: usize, last: usize) -> Vec<(usize, usize)> {
        let mut protected: Vec<_> = self
            .slots
            .overlapping(first, last)
            .map(|(&slot, _)| (slot, slot + ANSWER_BYTES))
            .collect();
        if !self.slots.aliases.is_empty() {
            crate::inplace::view_spans(first, last, |from, to, section, offset| {
                let end = offset + (to - from) as u64;
                for (&(_, slot), _) in self.slots.in_section(section, offset, end) {
                    let lo = slot.max(offset);
                    let hi = (slot + ANSWER_BYTES as u64).min(end);
                    protected.push((from + (lo - offset) as usize, from + (hi - offset) as usize));
                }
            });
        }
        protected
    }

    /// Snapshots the answered slices of a copy's source, including physical
    /// aliases and slots clipped at either end of the copy.
    pub(crate) fn source_patches(&self, at: usize, len: usize) -> Vec<AnswerPatch> {
        if at == 0 || len == 0 || self.slots.active.is_empty() {
            return Vec::new();
        }
        let Some(end) = at.checked_add(len) else {
            return Vec::new();
        };
        let mut ranges = self.answer_ranges(at, end);
        for (from, to) in &mut ranges {
            *from = (*from).max(at);
            *to = (*to).min(end);
        }
        ranges.sort_unstable();
        ranges.dedup();
        ranges.into_iter().filter_map(|(from, to)| {
            let len = to - from;
            let mut bytes = [0; ANSWER_BYTES];
            crate::host::read_into(from as *const u8, &mut bytes[..len])
                .then_some(AnswerPatch { offset: from - at, bytes, len })
        }).collect()
    }

    /// Shortens or splits sorted ranges at the answer slots. Excluding
    /// bytes from the store also protects them when the caller coalesces
    /// nearby writes, or its snapshot predates the current answer.
    pub(crate) fn keep_answers(
        &self,
        at: usize,
        parts: &[(usize, usize)],
    ) -> Option<Vec<(usize, usize)>> {
        let first = at.checked_add(parts.first()?.0)?;
        let last = at.checked_add(parts.last()?.1)?;
        if first >= last {
            return None;
        }
        let mut protected = self.answer_ranges(first, last);
        if protected.is_empty() {
            return None;
        }
        protected.sort_unstable();
        let mut protected = protected.into_iter().peekable();
        let mut outside = Vec::with_capacity(parts.len());
        for &(from, to) in parts {
            let mut from = at + from;
            let to = at + to;
            while let Some(&(start, end)) = protected.peek() {
                if start >= to {
                    break;
                }
                if from < start {
                    outside.push((from - at, start - at));
                }
                from = from.max(end);
                if end > to {
                    break;
                }
                protected.next();
            }
            if from < to {
                outside.push((from - at, to - at));
            }
        }
        (outside != parts).then_some(outside)
    }
}

enum Destination {
    Buffer(crate::shadow::PostbuildBuffer),
    Section(usize, u64),
}

fn shadow_only(mapped: bool, in_place: u8, port_constants: bool) -> bool {
    if mapped {
        !port_constants
    } else {
        in_place == 0
    }
}

impl Destination {
    /// Private memory can be opened as an in-place window at level 1, or
    /// as an in-place buffer at level 2. The constants port can also open
    /// section views. Skip these classes even if the current host copy is
    /// a shadow, since a later copy or alias could be opened in place.
    fn resolve(at: usize) -> Option<Self> {
        let end = at.checked_add(ANSWER_BYTES)?;
        if at == 0 || !at.is_multiple_of(ANSWER_BYTES) || crate::soft::any(at, end) {
            return None;
        }
        use crate::inplace::Cover;
        match crate::inplace::cover(at, ANSWER_BYTES) {
            Cover::None if shadow_only(false, crate::inplace::level(), crate::port::on()) => {
                crate::shadow::postbuild_buffer(at, ANSWER_BYTES).map(Self::Buffer)
            }
            Cover::Run(section, offset)
                if shadow_only(true, crate::inplace::level(), crate::port::on()) =>
            {
                Some(Self::Section(section, offset))
            }
            _ => None,
        }
    }

    fn backing(&self) -> Backing {
        match self {
            Self::Buffer(buffer) => Backing::Buffer(buffer.resource),
            Self::Section(section, offset) => Backing::Section(*section, *offset),
        }
    }

    fn write(&self, at: usize, size: u64) -> bool {
        let _writing = crate::watch::kernel_writing(at, ANSWER_BYTES);
        crate::host::write_postbuild_size(at, size)
    }
}

fn first_answer(at: usize, len: usize, size: Option<u64>) -> Option<Ticket> {
    if at == 0 {
        return None;
    }
    let _mapping = crate::watch::title_memory_reading();
    let destination = size.and_then(|_| Destination::resolve(at));
    let mut slots = slots_write();
    slots.invalidate(at, at.saturating_add(len));
    let (destination, size) = (destination.as_ref()?, size?);
    let streams = streams();
    if *streams != STREAMLESS {
        return None;
    }
    let ticket = slots.hold(at, destination.backing())?;
    if destination.write(at, size) {
        Some(ticket)
    } else {
        slots.release(ticket);
        None
    }
}

fn put_answer(ticket: Ticket, size: u64) -> bool {
    let _mapping = crate::watch::title_memory_reading();
    let destination = Destination::resolve(ticket.at);
    let mut slots = slots_write();
    if !slots.contains(ticket) {
        return false;
    }
    let streams = streams();
    if *streams != STREAMLESS {
        return false;
    }
    if let Some(destination) = destination
        .as_ref()
        .filter(|d| d.backing() == ticket.backing)
    {
        let mut current = [0; ANSWER_BYTES];
        let already_answered = crate::host::read_into(ticket.at as *const u8, &mut current)
            && u64::from_le_bytes(current) == size;
        if already_answered || destination.write(ticket.at, size) {
            return true;
        }
    }
    slots.release(ticket);
    false
}

fn postbuild_bytes(kind: u32) -> Option<usize> {
    match kind {
        COMPACTED_SIZE | 1 | 3 => Some(ANSWER_BYTES), // Compacted, tools visualization, current size.
        2 => Some(2 * ANSWER_BYTES), // Serialization size and bottom-level pointer count.
        _ => None,
    }
}

/// Read in fixed-size chunks, falling back to individual records when a
/// chunk cannot be read at once. Stop on the first indeterminate record.
fn walk_descs<const BYTES: usize>(
    count: u32,
    address: u64,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> bool {
    const CHUNK: usize = 4096;
    if count == 0 {
        return true;
    }
    if address == 0 || address.checked_add(u64::from(count) * BYTES as u64).is_none() {
        return false;
    }
    for first in (0..count as usize).step_by(CHUNK) {
        let start = address + (first * BYTES) as u64;
        let len = CHUNK.min(count as usize - first);
        if let Some(bytes) = title_bytes(start, len * BYTES) {
            if !bytes.chunks_exact(BYTES).all(&mut visit) {
                return false;
            }
        } else {
            for i in 0..len {
                if !title_bytes(start + (i * BYTES) as u64, BYTES).is_some_and(|bytes| visit(&bytes)) {
                    return false;
                }
            }
        }
    }
    true
}

fn walk_postbuilds(element: &Element, mut visit: impl FnMut(usize, u32, usize)) -> bool {
    walk_descs::<POSTBUILD_DESC_BYTES>(element.postbuilds, element.postbuild_descs, |post| {
        let (at, kind) = (qword(post, 0) as usize, dword(post, 8));
        let Some(len) = postbuild_bytes(kind) else { return false };
        if at.checked_add(len).is_none() {
            return false;
        }
        visit(at, kind, len);
        true
    })
}

/// Preflight the caller's batch before querying sizes or writing title memory.
/// The descriptors stay live and stable through the native builder call.
fn answer_sizes(this: *mut c_void, n: u32, descs: u64) -> Option<BTreeMap<usize, (Ticket, u64)>> {
    if !walk_descs::<ELEMENT_BYTES>(n, descs, |bytes| {
        walk_postbuilds(&Element::parse(bytes).expect("whole batched element"), |_, _, _| {})
    }) {
        return None;
    }
    let mut answered = BTreeMap::new();
    let mut pruned_at = None;
    let readable = walk_descs::<ELEMENT_BYTES>(n, descs, |bytes| {
        let element = Element::parse(bytes).expect("whole batched element");
        let mut size = None;
        walk_postbuilds(&element, |at, kind, len| {
            answered.remove(&at);
            let compacted = kind == COMPACTED_SIZE && at != 0 && at.is_multiple_of(ANSWER_BYTES);
            if compacted && answered.len() == SLOTS_MOST {
                // A different address can retire a ticket by overlapping its bytes.
                let slots = SLOTS.read().unwrap_or_else(|e| e.into_inner());
                if pruned_at != Some(slots.retired) {
                    answered.retain(|_, (ticket, _)| slots.contains(*ticket));
                    pruned_at = Some(slots.retired);
                }
            }
            let result = if compacted && answered.len() < SLOTS_MOST {
                *size.get_or_insert_with(|| max_size(this, &element))
            } else {
                None
            };
            if let Some(ticket) = first_answer(at, len, result) {
                answered.insert(at, (ticket, result.expect("answered size")));
            }
        })
    });
    readable.then_some(answered)
}

/// Suppress new tickets from other recordings during the opaque handoff.
struct OpaqueBatch;

impl Drop for OpaqueBatch {
    fn drop(&mut self) {
        slots_write().opaque_batches -= 1;
    }
}

fn build_with_answers(
    this: *mut c_void,
    n: u32,
    descs: u64,
    settle: impl FnOnce(fn()),
    build: impl FnOnce(),
) {
    let Some(answered) = answer_sizes(this, n, descs) else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!("DXR batch has unreadable or unsupported postbuild descriptions");
        }
        slots_write().opaque_batches += 1;
        let _opaque = OpaqueBatch;
        if has_active_tickets() {
            // No known bound on what the native builder can overwrite.
            // Let outstanding copy-back finish under the old protections.
            settle(|| slots_write().clear());
        }
        build();
        return;
    };
    build();
    // The builder may have recorded a size while it ran; the title needs
    // ours when it reads the slot.
    for (ticket, size) in answered.into_values() {
        put_answer(ticket, size);
    }
}

/// `XboxBvhBuilder::BuildRaytracingAccelerationStructureBatched2X`.
extern "system" fn batched(this: *mut c_void, list: *mut c_void, n: u32, descs: *const c_void) {
    let build = || {
        let real = REAL[BATCHED].load(Ordering::Acquire);
        if real != 0 {
            // SAFETY: the method the title imported, with the title's arguments.
            unsafe {
                let real: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *const c_void) =
                    std::mem::transmute(real);
                real(this, list, n, descs);
            }
        }
    };
    if answers() {
        build_with_answers(this, n, descs as u64, crate::host::with_copy_back_settled, build);
    } else {
        build();
    }
}

const BATCHED_SYMBOL: &str = "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z";
const PREBUILD_SYMBOL: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z";

fn wrapper_of(symbol: &str) -> Option<(usize, usize)> {
    match symbol {
        BATCHED_SYMBOL => Some((BATCHED, batched as *const () as usize)),
        PREBUILD_SYMBOL => Some((PREBUILD, prebuild as *const () as usize)),
        _ => None,
    }
}

/// The address to bind instead of the builder's own method, when compacted
/// sizes are answered and this is one of the two methods involved.
pub fn hook(symbol: &str, real: usize) -> Option<usize> {
    if real == 0 || !answers() {
        return None;
    }
    let (which, wrapper) = wrapper_of(symbol)?;
    REAL[which].store(real, Ordering::Release);
    Some(wrapper)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc_bytes(dest: u64, flags: u32, count: u32, descs: u64) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(dest.to_le_bytes()); // result
        b.extend(1u32.to_le_bytes()); // bottom level
        b.extend(flags.to_le_bytes());
        b.extend(count.to_le_bytes());
        b.extend(0u32.to_le_bytes()); // desc layout: an array
        b.extend(descs.to_le_bytes());
        b.extend(0u64.to_le_bytes()); // source
        b.extend(0x1_dc00_0000u64.to_le_bytes()); // scratch
        assert_eq!(b.len(), BUILD_DESC_BYTES);
        b
    }

    fn element_bytes(desc: &[u8], postbuilds: u32, postbuild_descs: u64) -> Vec<u8> {
        let mut b = desc.to_vec();
        b.extend(u64::from(postbuilds).to_le_bytes());
        b.extend(postbuild_descs.to_le_bytes());
        b.extend([0u8; 16]);
        assert_eq!(b.len(), ELEMENT_BYTES);
        b
    }

    fn geometry_bytes(indices: u32, vertices: u32) -> Vec<u8> {
        let mut b = vec![0u8; GEOMETRY_DESC_BYTES];
        b[0..4].copy_from_slice(&0u32.to_le_bytes()); // triangles
        b[4..8].copy_from_slice(&1u32.to_le_bytes());
        b[16..20].copy_from_slice(&57u32.to_le_bytes());
        b[20..24].copy_from_slice(&6u32.to_le_bytes());
        b[24..28].copy_from_slice(&indices.to_le_bytes());
        b[28..32].copy_from_slice(&vertices.to_le_bytes());
        b
    }

    #[test]
    fn copy_snapshots_current_answer_bytes_inside_wider_ranges() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        let mut data = [0u64, 0x0123_4567_89ab_cdef, 0];
        let at = data.as_mut_ptr() as usize;
        let ticket = slots_write().hold(at + 8, Backing::Buffer(at)).unwrap();
        let patches = CopyBack::lock().source_patches(at, 24);
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].offset, 8);
        assert_eq!(patches[0].bytes(), data[1].to_le_bytes());
        let clipped = CopyBack::lock().source_patches(at + 10, 3);
        assert_eq!(clipped[0].offset, 0);
        assert_eq!(clipped[0].bytes(), &patches[0].bytes()[2..5]);
        // The next execution sees the current answer.
        data[1] = 0x2000;
        let updated = CopyBack::lock().source_patches(at + 8, 8);
        assert_eq!(updated[0].bytes(), data[1].to_le_bytes());
        slots_write().release(ticket);
        assert!(CopyBack::lock().source_patches(at, 24).is_empty());
        assert_eq!(patches[0].bytes(), 0x0123_4567_89ab_cdefu64.to_le_bytes());
    }

    #[test]
    fn placed_and_captured_copies_resolve_answers_on_every_execution() {
        const TEST: &str = "dxr::tests::placed_and_captured_copies_resolve_answers_on_every_execution";
        const CHILD: &str = "VICTORY_TEST_COPY_DXR_ANSWERS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env(CHILD, "1")
                .env("VICTORY_BVH_BUILDER", "1")
                .env("VICTORY_BVH_SIZE_ANSWER", "1")
                .env("VICTORY_BVH_SIZE_COPY", "1")
                .env("VICTORY_COPIES_IN_PLACE", "1")
                .env("VICTORY_CARD_BUFFERS", "0")
                .env("VICTORY_INPLACE", "0")
                .output().unwrap();
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stdout));
            return;
        }
        let _one = crate::watch::one_test_at_a_time();
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = crate::host::host() else { return };
        assert!(answers());
        reset_slots();
        let mut source = [0u64; 3];
        let src = source.as_mut_ptr() as u64;
        let mut placed = [0u64; 3];
        let placed_at = placed.as_mut_ptr() as u64;
        let mut captured = [0u64; 3];
        let captured_at = captured.as_mut_ptr() as u64;
        let mut exact = 0u64;
        crate::shadow::register(0x2510, src, 24, false);
        crate::shadow::register(0x2511, placed_at, 24, false);
        let shadow = crate::shadow::find(src, 24).unwrap();
        let _destination = crate::shadow::find(placed_at, 24).unwrap();
        let producer = host.new_list().unwrap();
        shadow.refresh(&producer, src, 24);
        shadow.gpu_writes(&producer, src, 24);
        let (upload, data) = producer.upload(host, 24).unwrap();
        // SAFETY: the producer writes three qwords in its own shadow.
        unsafe {
            data.cast::<[u64; 3]>().write([5, 6, 7]);
            producer.list.CopyBufferRegion(&shadow.buffer, shadow.offset(src), &upload, 0, 24);
        }
        producer.close();

        let src_ticket = slots_write().hold(src as usize + 8, Backing::Buffer(0x2510)).unwrap();
        let dst_ticket = slots_write().hold(captured_at as usize + 16, Backing::Buffer(0x2512)).unwrap();
        source[1] = 100;
        captured[2] = 999;
        let place = crate::list::record_copy_memory_test(placed_at, src, 24);
        let capture = crate::list::record_copy_memory_test(captured_at, src, 24);
        let exact_capture = crate::list::record_copy_memory_test(&raw mut exact as u64, src + 8, 8);
        for answer in [200, 300] {
            // Update the active answer after recording, while the producer
            // continues to supply different GPU bytes at the copy position.
            source[1] = answer;
            let titles = [place, capture, exact_capture];
            let mut runs = vec![&producer];
            runs.extend(crate::list::host_runs(&titles));
            host.execute(&runs);
            assert_eq!(source[1], answer);
            assert_eq!(placed, [5, answer, 7]);
            assert_eq!(captured, [5, answer, 999]);
            assert_eq!(exact, answer);
        }
        let snapshot = host.new_list().unwrap();
        let answer_at = (src + 8) as usize;
        // Change the source during publication, after the execution has
        // taken its snapshot and before the capture writes its destination.
        snapshot.defer_write(answer_at as *mut u8, crate::queue::Written::Value(400), 8);
        assert!(crate::host::HostList::capture_copy(captured_at as usize, src as usize, 24, |separate| {
            assert!(separate);
            snapshot.separate_copy_buffer_states();
            &snapshot
        }));
        snapshot.close();
        host.execute(&[&snapshot]);
        assert_eq!(source[1], 400);
        assert_eq!(captured, [5, 300, 999]);
        for title in [place, capture, exact_capture] {
            crate::object::release(title);
        }
        slots_write().release(src_ticket);
        slots_write().release(dst_ticket);
        crate::shadow::unregister(0x2510, src);
        crate::shadow::unregister(0x2511, placed_at);
    }

    #[test]
    fn sizes_are_answered_unless_switched_off() {
        assert!(parse_answers(None));
        assert!(parse_answers(Some("1")));
        assert!(!parse_answers(Some(" 0 ")));
    }

    #[test]
    fn only_the_two_methods_are_wrapped() {
        assert_eq!(wrapper_of(BATCHED_SYMBOL).map(|w| w.0), Some(BATCHED));
        assert_eq!(wrapper_of(PREBUILD_SYMBOL).map(|w| w.0), Some(PREBUILD));
        assert_eq!(wrapper_of("?SomethingElse@XboxBvhBuilder@@QEAAXXZ"), None);
    }

    #[test]
    fn a_batched_element_holds_its_postbuild_descs() {
        let desc = desc_bytes(0xd_6000_8700, 0xa, 1, 0xd_1000_6ed0);
        let e = element_bytes(&desc, 1, 0x5f_f000_5d50);
        let got = Element::parse(&e).unwrap();
        let build = got.desc.unwrap();
        assert_eq!(
            (build.dest, got.postbuilds, got.postbuild_descs),
            (0xd_6000_8700, 1, 0x5f_f000_5d50)
        );
        assert!(build.plausible());
        assert_eq!(build.inputs, Inputs::parse(&desc[8..]).unwrap());
        assert!(got.has_streamless_layout());
        assert_eq!(Element::parse(&e[..72]), None);
    }

    fn writable(at: usize, parts: &[(usize, usize)]) -> Option<Vec<(usize, usize)>> {
        CopyBack::lock().keep_answers(at, parts)
    }

    fn reset_slots() {
        slots_write().clear();
    }

    #[test]
    fn a_late_store_stays_off_an_answered_slot() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        let at = 0x1000;
        assert_eq!(writable(at, &[(4, 20)]), None);
        let slot = at + 8;
        let ticket = slots_write().hold(slot, Backing::Buffer(1)).unwrap();
        assert_eq!(writable(at, &[(4, 20)]), Some(vec![(4, 8), (16, 20)]));
        assert_eq!(writable(at + 12, &[(0, 8)]), Some(vec![(4, 8)]));
        assert_eq!(writable(at, &[(8, 16)]), Some(Vec::new()));
        assert_eq!(writable(at + 16, &[(0, 16)]), None);
        assert_eq!(
            writable(at, &[(2, 10), (12, 14), (15, 20)]),
            Some(vec![(2, 8), (16, 20)])
        );
        slots_write().release(ticket);
        assert_eq!(writable(at, &[(4, 20)]), None);
    }

    #[test]
    fn a_capture_preserves_a_newer_answer_through_either_view() {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_WRITE, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
        };
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _one = crate::watch::one_test_at_a_time();
        reset_slots();
        const VIEW: usize = 64 << 10;
        // SAFETY: an anonymous section and two live writable views of it.
        unsafe {
            let section = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, VIEW as u32, std::ptr::null());
            assert!(!section.is_null());
            let first = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, VIEW);
            let alias = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, VIEW);
            assert!(!first.Value.is_null() && !alias.Value.is_null());
            let (at, other, id) = (first.Value as usize, alias.Value as usize, section as usize);
            {
                let _mapping = crate::watch::title_memory_remapping();
                crate::inplace::title_memory_view(at, VIEW, id, 0);
                crate::inplace::title_memory_view(other, VIEW, id, 0);
            }
            let older_capture = [1u8; 24];
            let ticket = slots_write().hold(at + 8, Backing::Section(id, 8)).unwrap();
            first.Value.cast::<u64>().add(1).write(0x2000);
            for dst in [at, other] {
                let guard = CopyBack::lock();
                crate::host::place::publish_back(dst, &older_capture, Some(&guard));
                let got = std::slice::from_raw_parts(dst as *const u8, 24);
                assert_eq!(&got[..8], &[1; 8]);
                assert_eq!(&got[8..16], &0x2000u64.to_le_bytes());
                assert_eq!(&got[16..], &[1; 8]);
            }
            assert!(slots_write().contains(ticket));
            slots_write().release(ticket);
            let _mapping = crate::watch::title_memory_remapping();
            crate::inplace::views_gone(at, VIEW);
            crate::inplace::views_gone(other, VIEW);
            assert_ne!(UnmapViewOfFile(first), 0);
            assert_ne!(UnmapViewOfFile(alias), 0);
            assert_ne!(CloseHandle(section), 0);
        }
    }

    #[test]
    fn a_store_pins_the_mapping_until_its_mask_is_done() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        let at = 0x1000;
        slots_write().hold(at, Backing::Buffer(1)).unwrap();
        let mask = CopyBack::lock();
        assert!(mask.pins_mapping());

        let (started, waiting) = std::sync::mpsc::channel();
        let (retired, done) = std::sync::mpsc::channel();
        let remap = std::thread::spawn(move || {
            started.send(()).unwrap();
            let _changing = crate::watch::title_memory_remapping();
            memory_changed(at, ANSWER_BYTES);
            retired.send(()).unwrap();
        });
        waiting.recv().unwrap();
        assert!(done.try_recv().is_err());
        assert_eq!(mask.keep_answers(at, &[(0, 8)]), Some(Vec::new()));
        drop(mask);
        done.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        remap.join().unwrap();
        assert_eq!(writable(at, &[(0, 8)]), None);
    }

    #[test]
    fn a_reused_slot_rejects_an_older_answer_and_cleanup() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        let slot = 0x1000;
        let old = slots_write().hold(slot, Backing::Buffer(1)).unwrap();
        memory_changed(slot, ANSWER_BYTES);
        assert!(!has_active_tickets());
        let new = slots_write().hold(slot, Backing::Buffer(1)).unwrap();
        assert_ne!(old.generation, new.generation);
        assert!(!put_answer(old, 0x2000));
        slots_write().release(old);
        assert_eq!(writable(slot, &[(0, 8)]), Some(Vec::new()));
        memory_changed(slot, 4096);
        assert_eq!(writable(slot, &[(0, 8)]), None);
    }

    #[test]
    fn serialization_releases_both_qwords_even_without_a_resolved_destination() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        let at = 0x1000;
        {
            let mut slots = slots_write();
            for offset in [0, 8, 16] {
                slots.hold(at + offset, Backing::Buffer(1)).unwrap();
            }
        }
        // An opaque input/build extension still has ordinary postbuilds.
        let post = postbuild(at as u64, 2);
        let mut batch = element_bytes(&desc_bytes(0x100, 0, 0, 0), 1, post.as_ptr() as u64);
        batch[8..12].copy_from_slice(&99u32.to_le_bytes());
        assert!(answer_sizes(std::ptr::null_mut(), 1, batch.as_ptr() as u64).unwrap().is_empty());
        assert_eq!(writable(at, &[(0, 24)]), Some(vec![(0, 16)]));
        reset_slots();
    }

    #[test]
    fn large_batches_and_postbuild_arrays_only_retire_overlapping_tickets() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        let at = 0x1000;
        for offset in [0, 8, 16] {
            slots_write().hold(at + offset, Backing::Buffer(1)).unwrap();
        }
        let desc = desc_bytes(0x100, 0, 0, 0);
        let mut batch = element_bytes(&desc, 0, 0).repeat(4097);
        assert!(answer_sizes(std::ptr::null_mut(), 4097, batch.as_ptr() as u64).unwrap().is_empty());
        assert_eq!(writable(at, &[(0, 24)]), Some(Vec::new()));
        let mut posts = postbuild(0, 3).repeat(4096);
        posts.extend(postbuild(at as u64, 2));
        batch.extend(element_bytes(&desc, 4097, posts.as_ptr() as u64));
        assert!(answer_sizes(std::ptr::null_mut(), 4098, batch.as_ptr() as u64).unwrap().is_empty());
        assert_eq!(writable(at, &[(0, 24)]), Some(vec![(0, 16)]));
        reset_slots();
    }

    #[test]
    fn opaque_output_at_the_same_address_uses_the_native_size() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        let output = std::cell::Cell::new(0x2000u64);
        let at = output.as_ptr().expose_provenance();
        let g = geometry_bytes(300, 120);
        let desc = desc_bytes(0x100, 0xa, 1, g.as_ptr() as u64);
        let compacted = postbuild(at as u64, COMPACTED_SIZE);
        let opaque = postbuild(at as u64, u32::MAX);
        crate::shadow::register(1, at as u64, ANSWER_BYTES as u64, true);
        reset_prebuild();
        *STREAMS.write().unwrap_or_else(|e| e.into_inner()) = STREAMLESS;
        for postbuild_address in [opaque.as_ptr() as u64, 0] {
            output.set(0x2000);
            let old = slots_write().hold(at, Backing::Buffer(1)).unwrap();
            let batch = [
                element_bytes(&desc, 1, compacted.as_ptr() as u64),
                element_bytes(&desc, 1, postbuild_address),
            ].concat();
            build_with_answers(std::ptr::null_mut(), 2, batch.as_ptr() as u64, |retire| {
                assert_eq!(output.get(), 0x2000, "preflight must precede even the first answer");
                assert!(slots_write().contains(old));
                assert_eq!(writable(at, &[(0, 8)]), Some(Vec::new()), "pending copy-back stays masked");
                retire();
            }, || {
                assert!(writable(at, &[(0, 8)]).is_none(), "native copy-back has the slot");
                output.set(0x3000);
            });
            assert_eq!(output.get(), 0x3000);
            assert!(!put_answer(old, 0x2000));
        }
        crate::shadow::unregister(1, at as u64);
    }

    #[test]
    fn opaque_output_through_a_backing_alias_is_unmasked_after_copy_back() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        const VIEW: usize = 64 << 10;
        let (at, alias, section) = (0x37_0450_0000, 0x37_0480_0000, 0xa573a);
        {
            let _changing = crate::watch::title_memory_remapping();
            crate::inplace::title_memory_view(at, VIEW, section, 0);
            crate::inplace::title_memory_view(alias, VIEW, section, 0);
        }
        let backing = Backing::Section(section, 0);
        let old = slots_write().hold(at, backing).unwrap();
        let opaque = postbuild(alias as u64, u32::MAX);
        let batch = element_bytes(&desc_bytes(0x100, 0, 0, 0), 1, opaque.as_ptr() as u64);
        build_with_answers(std::ptr::null_mut(), 1, batch.as_ptr() as u64, |retire| {
            assert_eq!(writable(alias, &[(0, 8)]), Some(Vec::new()));
            retire();
        }, || {
            assert!(writable(alias, &[(0, 8)]).is_none());
            assert!(slots_write().hold(at, backing).is_none(), "publication is suspended during the native call");
        });
        assert!(writable(at, &[(0, 8)]).is_none());
        assert!(!put_answer(old, 0x2000));
        let _changing = crate::watch::title_memory_remapping();
        crate::watch::title_memory_unmapping(at, VIEW);
        crate::watch::title_memory_unmapping(alias, VIEW);
    }

    fn postbuild(at: u64, kind: u32) -> Vec<u8> {
        let mut bytes = at.to_le_bytes().to_vec();
        bytes.extend(u64::from(kind).to_le_bytes());
        bytes
    }

    /// The mock builder charges 0x1000 per geometry and more with transforms.
    extern "system" fn told(
        _: *mut c_void,
        inputs: *const c_void,
        _: *const c_void,
        info: *mut u64,
    ) {
        let inputs = Inputs::parse(&title_bytes(inputs as u64, INPUTS_BYTES).unwrap()).unwrap();
        let transformed = geometries(&inputs)
            .unwrap()
            .iter()
            .any(|g| matches!(g, Geometry::Triangles { transform, .. } if *transform != 0));
        // SAFETY: the test's inputs and its three qwords.
        unsafe {
            info.write(u64::from(inputs.count) * 0x1000 + u64::from(transformed) * 0x8000);
            info.add(1).write(0x40);
            info.add(2).write(0x20);
        }
    }

    fn reset_prebuild() {
        *STREAMS.write().unwrap_or_else(|e| e.into_inner()) = 0;
        REAL[PREBUILD].store(told as *const () as usize, Ordering::Release);
    }

    #[test]
    fn unmatched_xbox_streams_bypass_prebuild_answers() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_prebuild();
        let g = geometry_bytes(300, 120);
        let desc = desc_bytes(0x100, 0xa, 1, g.as_ptr() as u64);
        let mut batch = element_bytes(&desc, 0, 0);
        let this = std::ptr::null_mut();
        let mut info = [0; 3];
        let mut ask = |stream| prebuild(this, desc[8..].as_ptr().cast(), stream, info.as_mut_ptr());
        ask(std::ptr::null());
        assert_eq!(
            max_size(this, &Element::parse(&batch).unwrap()),
            Some(0x1000)
        );
        batch[64] = 1;
        assert_eq!(max_size(this, &Element::parse(&batch).unwrap()), None);
        batch[64] = 0;
        ask(std::ptr::dangling());
        assert_eq!(max_size(this, &Element::parse(&batch).unwrap()), None);
    }

    #[test]
    fn a_transform_change_requeries_the_builder_despite_equal_counts() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_prebuild();
        let mut g = geometry_bytes(300, 120);
        let desc = desc_bytes(0x100, 0xa, 1, g.as_ptr() as u64);
        let this = std::ptr::null_mut();
        let mut info = [0; 3];
        prebuild(
            this,
            desc[8..].as_ptr().cast(),
            std::ptr::null(),
            info.as_mut_ptr(),
        );
        assert_eq!(info[0], 0x1000);
        g[8..16].copy_from_slice(&0x1000u64.to_le_bytes());
        let batch = element_bytes(&desc, 0, 0);
        assert_eq!(
            max_size(this, &Element::parse(&batch).unwrap()),
            Some(0x9000)
        );
    }

    #[test]
    fn a_new_builder_at_the_same_address_gets_its_own_prebuild_size() {
        unsafe extern "system" fn size_of_builder(
            this: *mut c_void,
            _: *const c_void,
            _: *const c_void,
            info: *mut u64,
        ) {
            // SAFETY: the test passes its live builder cell and output.
            unsafe { info.write((*this.cast::<std::cell::Cell<u64>>()).get()) };
        }
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_prebuild();
        REAL[PREBUILD].store(size_of_builder as *const () as usize, Ordering::Release);
        let builder = std::cell::Cell::new(0x1000u64);
        let this = std::ptr::from_ref(&builder).cast_mut().cast();
        let geom = geometry_bytes(300, 120);
        let desc = desc_bytes(0x100, 0xa, 1, geom.as_ptr() as u64);
        let mut info = [0; 3];
        prebuild(this, desc[8..].as_ptr().cast(), std::ptr::null(), info.as_mut_ptr());
        assert_eq!(info[0], 0x1000);
        builder.set(0x4000);
        let batch = element_bytes(&desc, 0, 0);
        assert_eq!(max_size(this, &Element::parse(&batch).unwrap()), Some(0x4000));
    }

    #[test]
    fn a_stream_change_between_query_and_publication_rejects_the_answer() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        if crate::inplace::level() != 0 {
            return;
        }
        reset_prebuild();
        let geom = geometry_bytes(300, 120);
        let desc = desc_bytes(0x100, 0xa, 1, geom.as_ptr() as u64);
        let batch = element_bytes(&desc, 0, 0);
        let mut info = [0; 3];
        let this = std::ptr::null_mut();
        prebuild(this, desc[8..].as_ptr().cast(), std::ptr::null(), info.as_mut_ptr());
        let size = max_size(this, &Element::parse(&batch).unwrap());
        assert_eq!(size, Some(0x1000));
        let mut answers = [0xAAAAu64; 2];
        let at = answers.as_mut_ptr().expose_provenance();
        crate::shadow::register(1, at as u64, (2 * ANSWER_BYTES) as u64, true);
        let ticket = first_answer(at, ANSWER_BYTES, size).unwrap();
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let mut info = [0; 3];
                prebuild(std::ptr::null_mut(), desc[8..].as_ptr().cast(), std::ptr::dangling(), info.as_mut_ptr());
            }).join().unwrap();
        });
        assert!(first_answer(at + ANSWER_BYTES, ANSWER_BYTES, size).is_none());
        assert_eq!(answers, [0x1000, 0xAAAA]);
        answers[0] = 0xBBBB;
        assert!(!put_answer(ticket, size.unwrap()));
        assert_eq!(answers[0], 0xBBBB);
        assert!(slots_write().contains(ticket));
        crate::shadow::unregister(1, at as u64);
    }

    #[test]
    fn an_answer_requires_a_live_buffer_holding_all_eight_bytes() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        if crate::inplace::level() != 0 {
            return;
        }
        *STREAMS.write().unwrap_or_else(|e| e.into_inner()) = STREAMLESS;
        let mut bytes = Box::new([0xAAAAu64; 2]);
        let base = bytes.as_mut_ptr().expose_provenance();
        let answer = |at| first_answer(at, ANSWER_BYTES, Some(0x2000));
        assert!(answer(base).is_none(), "unregistered process memory");
        crate::shadow::register(1, base as u64, 2 * ANSWER_BYTES as u64, false);
        assert!(answer(base).is_none(), "buffer does not own the memory");
        crate::shadow::unregister(1, base as u64);
        crate::shadow::register(1, base as u64, (2 * ANSWER_BYTES - 1) as u64, true);
        assert!(
            answer(base + ANSWER_BYTES).is_none(),
            "final byte lies outside the buffer"
        );
        assert_eq!(*bytes, [0xAAAA; 2]);
        let old = answer(base).unwrap();
        assert_eq!(*bytes, [0x2000, 0xAAAA]);
        crate::shadow::unregister(1, base as u64);
        assert!(writable(base, &[(0, ANSWER_BYTES)]).is_none());
        // The same object and allocation addresses can be reused.
        crate::shadow::register(1, base as u64, ANSWER_BYTES as u64, true);
        let new = answer(base).unwrap();
        assert_ne!(old, new);
        assert!(!put_answer(old, 0x3000));
        assert_eq!(*bytes, [0x2000, 0xAAAA]);
        crate::shadow::unregister(1, base as u64);
    }

    #[cfg(windows)]
    #[test]
    fn a_readonly_live_buffer_cannot_hold_an_answer() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READONLY, VirtualAlloc, VirtualFree,
        };
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        if crate::inplace::level() != 0 {
            return;
        }
        *STREAMS.write().unwrap_or_else(|e| e.into_inner()) = STREAMLESS;
        // SAFETY: the test owns the allocation until VirtualFree below.
        let page = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READONLY,
            )
        };
        assert!(!page.is_null());
        let at = page as usize;
        crate::shadow::register(1, at as u64, ANSWER_BYTES as u64, true);
        assert!(first_answer(at, ANSWER_BYTES, Some(0x2000)).is_none());
        assert_eq!(writable(at, &[(0, ANSWER_BYTES)]), None);
        // SAFETY: the qword is still committed and readable.
        assert_eq!(unsafe { page.cast::<u64>().read() }, 0);
        crate::shadow::unregister(1, at as u64);
        // SAFETY: the test owns the allocation and has unregistered it.
        assert_ne!(unsafe { VirtualFree(page, 0, MEM_RELEASE) }, 0);
    }

    #[cfg(windows)]
    #[test]
    fn virtual_free_commits_ticket_retirement_and_preserves_the_error_on_failure() {
        use crate::watch::title_virtual_free;
        use windows_sys::Win32::Foundation::GetLastError;
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
            VirtualFree,
        };
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        if !answers() {
            return;
        }
        const PAGE: usize = 4096;
        // SAFETY: the test owns the reservation until the final release.
        let page = unsafe { VirtualAlloc(std::ptr::null(), 3 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        assert!(!page.is_null());
        let at = page as usize;
        let tickets = [0, PAGE, 2 * PAGE].map(|off| {
            slots_write().hold(at + off, Backing::Buffer(1)).unwrap()
        });
        for (address, len) in [(at, PAGE), (at + PAGE, 0)] {
            // SAFETY: both invalid releases are rejected by the OS.
            let native = unsafe { VirtualFree(address as *mut _, len, MEM_RELEASE) };
            // SAFETY: reads the calling thread's error before further API calls.
            let expected = unsafe { GetLastError() };
            assert_eq!(native, 0);
            // SAFETY: the addresses are in the test's reservation.
            let wrapped = unsafe { title_virtual_free(address, len, MEM_RELEASE) };
            // SAFETY: as for the native call above.
            let error = unsafe { GetLastError() };
            assert_eq!((wrapped, error), (0, expected));
            let slots = slots_write();
            assert!(tickets.iter().all(|&ticket| slots.contains(ticket)));
        }
        // SAFETY: the test owns both intersected pages.
        assert_ne!(unsafe { title_virtual_free(at + PAGE - 1, 2, MEM_DECOMMIT) }, 0);
        {
            let slots = slots_write();
            assert!(!slots.contains(tickets[0]));
            assert!(!slots.contains(tickets[1]));
            assert!(slots.contains(tickets[2]));
        }
        // SAFETY: the test owns the reservation and no longer uses it.
        assert_ne!(unsafe { title_virtual_free(at, 0, MEM_RELEASE) }, 0);
        assert!(slots_write().active.is_empty());
    }

    #[test]
    fn direct_gpu_placement_does_not_get_a_synthetic_answer() {
        assert!(shadow_only(false, 0, true));
        assert!(!shadow_only(false, 1, false));
        assert!(!shadow_only(false, 2, false));
        assert!(!shadow_only(true, 0, true));
        assert!(!shadow_only(true, 2, true));
        assert!(shadow_only(true, 2, false));
        for in_place in 0..=2 {
            for port_constants in [false, true] {
                assert_eq!(placement_allows_answers(in_place, port_constants), in_place == 0 || !port_constants);
            }
        }
    }

    #[test]
    fn aliases_match_backing_bytes_and_retire_with_the_owning_view() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        const VIEW: usize = 64 << 10;
        let (one, two, section) = (0x37_0450_0000, 0x37_0480_0000, 0xa573a);
        {
            let _changing = crate::watch::title_memory_remapping();
            crate::inplace::title_memory_view(one, 2 * VIEW, section, 0);
            crate::inplace::title_memory_view(two, VIEW, section, VIEW as u64);
        }
        assert_eq!(
            Destination::resolve(one + VIEW).is_some(),
            !crate::port::on()
        );
        let (at, alias) = (one + VIEW, two);
        let old = slots_write()
            .hold(at + 8, Backing::Section(section, (VIEW + 8) as u64))
            .unwrap();
        assert_eq!(writable(alias, &[(4, 20)]), Some(vec![(4, 8), (16, 20)]));
        assert_eq!(CopyBack::lock().answer_ranges(alias + 8, alias + 16), vec![(alias + 8, alias + 16)]);
        assert_eq!(CopyBack::lock().answer_ranges(alias + 7, alias + 16), vec![(alias + 8, alias + 16)]);
        first_answer(alias + 8, postbuild_bytes(2).unwrap(), None);
        assert!(writable(at, &[(4, 20)]).is_none());
        let new = slots_write().hold(at + 8, old.backing).unwrap();
        {
            let _changing = crate::watch::title_memory_remapping();
            crate::watch::title_memory_unmapping(one, 2 * VIEW);
        }
        assert!(!put_answer(new, 0x3000));
        assert!(writable(alias, &[(4, 20)]).is_none());
        {
            let _changing = crate::watch::title_memory_remapping();
            crate::watch::title_memory_unmapping(two, VIEW);
        }
        // A handle can be recycled after the owning section has gone.
        slots_write().hold(at + 8, old.backing).unwrap();
        section_released(section);
        assert!(slots_write().active.is_empty());
    }

    #[test]
    fn a_compacted_size_is_answered_with_what_the_builder_said() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        if crate::inplace::level() != 0 {
            return;
        }
        reset_prebuild();
        let mut slots = Box::new([0xAAAAu64; 4]);
        let base = slots.as_mut_ptr().expose_provenance();
        crate::shadow::register(1, base as u64, (4 * ANSWER_BYTES) as u64, true);
        let slot = |k: usize| (base + k * ANSWER_BYTES) as u64;
        let posts = [
            postbuild(slot(0), COMPACTED_SIZE),
            postbuild(slot(1), COMPACTED_SIZE),
            [postbuild(slot(2), COMPACTED_SIZE), postbuild(slot(3), 3)].concat(),
        ];
        // The title asks the first structure's size before the build.
        let asked = geometry_bytes(300, 120).repeat(2);
        let asked_desc = desc_bytes(0x100, 0xa, 2, asked.as_ptr() as u64);
        let mut info = [0u64; 3];
        prebuild(
            std::ptr::null_mut(),
            asked_desc[8..].as_ptr().cast(),
            std::ptr::null(),
            info.as_mut_ptr(),
        );
        assert_eq!(info[0], 0x2000);
        // Each build queries the live builder.
        let one = geometry_bytes(300, 120).repeat(2);
        let two = geometry_bytes(30, 90).repeat(3);
        let three = geometry_bytes(30, 90);
        let geometry_pointers = [three.as_ptr()];
        let mut pointer_desc = desc_bytes(0xd_6000_8100, 0xa, 1, geometry_pointers.as_ptr() as u64);
        pointer_desc[20..24].copy_from_slice(&1u32.to_le_bytes());
        let descs = [
            element_bytes(
                &desc_bytes(0xd_6000_0100, 0xa, 2, one.as_ptr() as u64),
                1,
                posts[0].as_ptr() as u64,
            ),
            element_bytes(
                &desc_bytes(0xd_6000_4100, 0xa, 3, two.as_ptr() as u64),
                1,
                posts[1].as_ptr() as u64,
            ),
            element_bytes(&pointer_desc, 2, posts[2].as_ptr() as u64),
        ];
        let elements = [
            descs[0].as_slice(),
            descs[1].as_slice(),
            descs[2].as_slice(),
        ]
        .concat();
        // A slot that held an older answer and is now asked for another
        // kind of information is the builder's again.
        slots_write()
            .hold(slot(3) as usize, Backing::Buffer(1))
            .unwrap();
        let answered = answer_sizes(std::ptr::null_mut(), 3, elements.as_ptr() as u64).unwrap();
        let values: Vec<_> = answered
            .values()
            .map(|&(ticket, size)| (ticket.at as u64, size))
            .collect();
        assert_eq!(
            values,
            [(slot(0), 0x2000), (slot(1), 0x3000), (slot(2), 0x1000)]
        );
        assert_eq!(*slots, [0x2000, 0x3000, 0x1000, 0xAAAA]);
        slots[0] = 0x80;
        let (ticket, size) = answered[&base];
        assert!(put_answer(ticket, size));
        assert_eq!(slots[0], 0x2000);
        // The builder's stores land late: off the answered slots only.
        assert_eq!(writable(base, &[(0, 32)]), Some(vec![(24, 32)]));
        crate::shadow::unregister(1, base as u64);
    }

    #[test]
    fn repeated_outputs_keep_only_the_latest_replay_ticket() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        if crate::inplace::level() != 0 {
            return;
        }
        reset_prebuild();
        *STREAMS.write().unwrap_or_else(|e| e.into_inner()) = STREAMLESS;
        let output = std::cell::Cell::new(0u64);
        let at = output.as_ptr().expose_provenance();
        crate::shadow::register(1, at as u64, ANSWER_BYTES as u64, true);
        let g = geometry_bytes(300, 120);
        let desc = desc_bytes(0x100, 0xa, 1, g.as_ptr() as u64);
        let posts = postbuild(at as u64, COMPACTED_SIZE).repeat(4097);
        let batch = element_bytes(&desc, 4097, posts.as_ptr() as u64);
        let answered = answer_sizes(std::ptr::null_mut(), 1, batch.as_ptr() as u64).unwrap();
        assert_eq!(answered.len(), 1);
        let (ticket, size) = answered[&at];
        assert!(slots_write().contains(ticket));
        assert_eq!(size, 0x1000);
        assert_eq!(output.get(), size);
        crate::shadow::unregister(1, at as u64);
    }

    #[test]
    fn overlapping_output_frees_replay_capacity_at_the_cap() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_slots();
        if crate::inplace::level() != 0 {
            return;
        }
        reset_prebuild();
        *STREAMS.write().unwrap_or_else(|e| e.into_inner()) = STREAMLESS;
        let mut outputs = vec![0u64; SLOTS_MOST + 1];
        let base = outputs.as_mut_ptr().expose_provenance();
        crate::shadow::register(1, base as u64, (outputs.len() * ANSWER_BYTES) as u64, true);
        let slot = |k: usize| (base + k * ANSWER_BYTES) as u64;
        let mut posts = Vec::new();
        for k in 0..SLOTS_MOST {
            posts.extend(postbuild(slot(k), COMPACTED_SIZE));
        }
        // An unaligned output retires a ticket without reusing its address.
        let retired = slot(SLOTS_MOST - 1);
        posts.extend(postbuild(retired + 4, 3));
        let last = slot(SLOTS_MOST) as usize;
        posts.extend(postbuild(last as u64, COMPACTED_SIZE));
        let g = geometry_bytes(300, 120);
        let desc = desc_bytes(0x100, 0xa, 1, g.as_ptr() as u64);
        let batch = element_bytes(&desc, (SLOTS_MOST + 2) as u32, posts.as_ptr() as u64);
        let answered = answer_sizes(std::ptr::null_mut(), 1, batch.as_ptr() as u64).unwrap();
        crate::shadow::unregister(1, base as u64);

        assert_eq!(outputs[SLOTS_MOST], 0x1000);
        assert_eq!(answered.len(), SLOTS_MOST);
        assert!(!answered.contains_key(&(retired as usize)));
        assert_eq!(answered[&last].1, 0x1000);
    }
}
