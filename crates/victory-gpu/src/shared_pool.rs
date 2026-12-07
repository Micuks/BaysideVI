//! Shared write-back (`L0`) buffer heap pool (`VICTORY_SHARED_POOL=0` disables).
//!
//! Title shadow buffers and loose windows (`64 KiB..=8 MiB`) previously called
//! `CreateCommittedResource` + `MakeResident` individually on every new buffer
//! (`6,200+` residency waits / `880+ ms` per driving session). Placing them
//! inside shared `ID3D12Heap` slabs via `CreatePlacedResource` reduces
//! `MakeResident` waits by ~50x while keeping `ID3D12Resource` refcount at `1`
//! (via COM `SetPrivateDataInterface` reclamation, matching [`crate::pool`])
//! so `Shadow::drop` continues returning buffers to `EXACT_SPARE` /
//! `SHARED_RESIDENT_SPARE` cleanly.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Placement alignment and slot unit (64 KiB).
const SLOT: u64 = 64 << 10;
/// Slab size on systems with > 32 GiB RAM (64 MiB = 1024 slots = 16 u64 words).
const BLOCK_NORMAL: u64 = 64 << 20;
/// Slab size on <= 32 GiB RAM systems (16 MiB = 256 slots = 4 u64 words).
const BLOCK_LIMITED: u64 = 16 << 20;
/// Largest power-of-two buffer placed in a normal slab (8 MiB = 128 slots).
const MAX_ONE_NORMAL: u64 = 8 << 20;
/// Largest power-of-two buffer placed in a limited-RAM slab (4 MiB = 64 slots).
const MAX_ONE_LIMITED: u64 = 4 << 20;

/// Whether shared buffers are suballocated from shared heaps (`VICTORY_SHARED_POOL=0`: off).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHARED_POOL").is_none_or(|v| v != "0"))
}

fn slab_config(limited: bool) -> (u64, u64) {
    if limited {
        (BLOCK_LIMITED, MAX_ONE_LIMITED)
    } else {
        (BLOCK_NORMAL, MAX_ONE_NORMAL)
    }
}

struct SlabBits {
    used: Vec<u64>,
    ever_used: Vec<u64>,
    free: usize,
    total: usize,
}

impl SlabBits {
    fn new(total_slots: usize) -> Self {
        let words = total_slots / 64;
        Self {
            used: vec![0u64; words],
            ever_used: vec![0u64; words],
            free: total_slots,
            total: total_slots,
        }
    }

    /// Reserves `n` contiguous power-of-two aligned slots (`n` in `1..=128`).
    /// Returns `(first_slot, fresh)` where `fresh` is true if none of the
    /// reserved slots were ever allocated before on this heap.
    fn take(&mut self, n: usize) -> Option<(usize, bool)> {
        if self.free < n || n == 0 || !n.is_power_of_two() || n > 128 {
            return None;
        }
        if n <= 64 {
            let mask_base = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
            for w in 0..self.used.len() {
                let u = self.used[w];
                if u == u64::MAX {
                    continue;
                }
                let mut bit = 0usize;
                while bit < 64 {
                    let m = mask_base << bit;
                    if (u & m) == 0 {
                        let fresh = (self.ever_used[w] & m) == 0;
                        self.used[w] = u | m;
                        self.ever_used[w] |= m;
                        self.free -= n;
                        return Some((w * 64 + bit, fresh));
                    }
                    bit += n;
                }
            }
            None
        } else {
            // n == 128: two aligned consecutive 64-slot words.
            let mut w = 0usize;
            while w + 1 < self.used.len() {
                if self.used[w] == 0 && self.used[w + 1] == 0 {
                    let fresh = self.ever_used[w] == 0 && self.ever_used[w + 1] == 0;
                    self.used[w] = u64::MAX;
                    self.used[w + 1] = u64::MAX;
                    self.ever_used[w] = u64::MAX;
                    self.ever_used[w + 1] = u64::MAX;
                    self.free -= 128;
                    return Some((w * 64, fresh));
                }
                w += 2;
            }
            None
        }
    }

    /// Releases `n` contiguous slots starting at `first`. Returns true if the
    /// slab is now completely empty.
    fn give(&mut self, first: usize, n: usize) -> bool {
        if n <= 64 {
            let w = first / 64;
            let bit = first % 64;
            let m = (if n == 64 { u64::MAX } else { (1u64 << n) - 1 }) << bit;
            self.used[w] &= !m;
        } else {
            let w = first / 64;
            self.used[w] = 0;
            self.used[w + 1] = 0;
        }
        self.free += n;
        self.free == self.total
    }
}

struct Slab {
    id: u64,
    heap: ID3D12Heap,
    bits: SlabBits,
}

#[derive(Default)]
struct Pool {
    next_id: u64,
    slabs: Vec<Slab>,
}

static POOL: Mutex<Pool> = Mutex::new(Pool { next_id: 1, slabs: Vec::new() });

#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    slab_id: u64,
    first: usize,
    n: usize,
}

struct Methods([*const (); 3]);
// SAFETY: function pointers only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: standard COM QueryInterface contract.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: `this` is a live `Reclaim` allocation.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: `this` is a live `Reclaim` allocation; last ref frees it.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            release_slots(gone.slab_id, gone.first, gone.n);
        }
        left
    }
}

fn release_slots(slab_id: u64, first: usize, n: usize) {
    // Drop any emptied `ID3D12Heap` outside the pool lock.
    let dropped_heap: Option<ID3D12Heap> = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let mut drop_idx = None;
        for (i, slab) in pool.slabs.iter_mut().enumerate() {
            if slab.id == slab_id {
                let empty = slab.bits.give(first, n);
                // Keep at most one idle slab warm so rapid churn does not
                // immediately recreate a heap; release extra empty slabs.
                if empty && pool.slabs.len() > 1 {
                    drop_idx = Some(i);
                }
                break;
            }
        }
        drop_idx.map(|i| pool.slabs.swap_remove(i).heap)
    };
    drop(dropped_heap);
}

fn attach_reclaim(buffer: &ID3D12Resource, slab_id: u64, first: usize, n: usize) -> bool {
    const KEY: GUID = GUID::from_u128(0x9c4b_1a7d_3e82_4f10_8b65_2d7a_e01f_94a2);
    let raw = Box::into_raw(Box::new(Reclaim {
        methods: &RECLAIM.0,
        references: AtomicU32::new(1),
        slab_id,
        first,
        n,
    }));
    // SAFETY: `raw` is a valid COM object with refcount 1; `from_raw` takes
    // ownership and drops our ref after `SetPrivateDataInterface` adds its own.
    unsafe {
        let obj = IUnknown::from_raw(raw.cast());
        if buffer.SetPrivateDataInterface(&KEY, &obj).is_err() {
            // Keep slots permanently reserved rather than reusing under a live resource.
            std::mem::forget(obj);
            return false;
        }
    }
    true
}

fn create_slab_heap(
    device: &ID3D12Device,
    block_bytes: u64,
    caller: &'static std::panic::Location<'static>,
) -> Option<ID3D12Heap> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: block_bytes,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        },
        Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | crate::host::not_resident(),
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain D3D12 heap creation.
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
        tracing::warn!(error = %e, size_mb = block_bytes >> 20, "no shared buffer pool heap; falling back to committed");
        return None;
    }
    let heap = heap?;
    if let Err(e) = crate::host::resident(device, &heap).and_then(|()| crate::host::mapped_at(device, caller)) {
        tracing::warn!(error = %e, size_mb = block_bytes >> 20, "shared buffer pool heap could not be made resident");
        return None;
    }
    crate::ledger::note(&heap, crate::ledger::slot_at("shared buffer pool", caller, false), block_bytes, || {
        format!("a {} MB heap of shared buffers", block_bytes >> 20)
    });
    Some(heap)
}

/// Allocates a persistently mapped write-back (`L0`) UAV-capable shared buffer of
/// `size` bytes placed inside a resident shared `ID3D12Heap`, returning `None`
/// if `size` is ineligible or placement fails (caller falls back to committed).
#[track_caller]
pub(crate) fn buffer(host: &crate::host::Host, size: u64, zero: bool) -> Option<(ID3D12Resource, *mut u8)> {
    let (block_bytes, max_one) = slab_config(crate::residency::limited_host_ram());
    if !on() || size == 0 || size > max_one || !size.is_multiple_of(SLOT) {
        return None;
    }
    let n = (size / SLOT) as usize;
    if !n.is_power_of_two() || n > 128 {
        return None;
    }
    let caller = std::panic::Location::caller();

    // 1. Try reserving slots in an existing slab.
    let mut reserved: Option<(u64, ID3D12Heap, usize, bool)> = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        pool.slabs.iter_mut().find_map(|slab| {
            slab.bits.take(n).map(|(first, fresh)| (slab.id, slab.heap.clone(), first, fresh))
        })
    };

    // 2. If no slab had room, allocate a new resident heap OUTSIDE the lock.
    if reserved.is_none() {
        let heap = create_slab_heap(&host.device, block_bytes, caller)?;
        let total_slots = (block_bytes / SLOT) as usize;
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let id = pool.next_id;
        pool.next_id = id.wrapping_add(1).max(1);
        let mut bits = SlabBits::new(total_slots);
        let (first, fresh) = bits.take(n)?;
        let heap_clone = heap.clone();
        pool.slabs.push(Slab { id, heap, bits });
        reserved = Some((id, heap_clone, first, fresh));
    }

    let (slab_id, heap, first, fresh) = reserved?;
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    let mut data = std::ptr::null_mut();
    // SAFETY: 64 KiB-aligned non-overlapping subrange inside a live resident heap.
    let made = unsafe {
        host.device
            .CreatePlacedResource(
                &heap,
                (first as u64) * SLOT,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
            .and_then(|()| {
                let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                b.Map(0, None, Some(&mut data))
            })
    };
    let Ok(()) = made else {
        release_slots(slab_id, first, n);
        return None;
    };
    let buffer = buffer?;
    let ptr = data.cast::<u8>();
    if zero && !fresh {
        // SAFETY: exclusive ownership of `size` persistently mapped bytes.
        unsafe { std::ptr::write_bytes(ptr, 0, size as usize) };
    }
    let _ = attach_reclaim(&buffer, slab_id, first, n);
    #[cfg(feature = "diagnostics")]
    crate::book::made(&buffer, || "a pooled shared buffer".into());
    Some((buffer, ptr))
}

/// Drops any completely empty shared slabs immediately (called on memory trim).
pub(crate) fn trim_empty() {
    let dropped: Vec<ID3D12Heap> = {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        let mut i = 0;
        while i < pool.slabs.len() {
            if pool.slabs[i].bits.free == pool.slabs[i].bits.total {
                out.push(pool.slabs.swap_remove(i).heap);
            } else {
                i += 1;
            }
        }
        out
    };
    drop(dropped);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slab_bits_allocates_reuses_and_tracks_freshness_across_all_sizes() {
        let mut bits = SlabBits::new(256); // 16 MiB slab (4 words)
        // Allocate 128 slots (8 MiB) -> starts at 0, fresh.
        assert_eq!(bits.take(128), Some((0, true)));
        assert_eq!(bits.free, 128);
        // Allocate 64 slots (4 MiB) -> starts at 128, fresh.
        assert_eq!(bits.take(64), Some((128, true)));
        // Allocate 1, 2, 4, 8, 16, 32 slots in word 3 (192..256).
        assert_eq!(bits.take(1), Some((192, true)));
        assert_eq!(bits.take(2), Some((194, true))); // aligned to 2
        assert_eq!(bits.take(4), Some((196, true))); // aligned to 4
        assert_eq!(bits.take(8), Some((200, true))); // aligned to 8
        assert_eq!(bits.take(16), Some((208, true))); // aligned to 16
        assert_eq!(bits.take(32), Some((224, true))); // aligned to 32
        assert_eq!(bits.free, 1); // only slot 193 left
        assert_eq!(bits.take(2), None);
        assert_eq!(bits.take(1), Some((193, true)));
        assert_eq!(bits.free, 0);

        // Free the 64-slot block and reallocate -> reused (`fresh == false`).
        assert!(!bits.give(128, 64));
        assert_eq!(bits.take(64), Some((128, false)));

        // Free everything -> returns `true` (empty) only on last release.
        assert!(!bits.give(0, 128));
        assert!(!bits.give(128, 64));
        assert!(!bits.give(192, 1));
        assert!(!bits.give(193, 1));
        assert!(!bits.give(194, 2));
        assert!(!bits.give(196, 4));
        assert!(!bits.give(200, 8));
        assert!(!bits.give(208, 16));
        assert!(bits.give(224, 32));
        assert_eq!(bits.free, 256);
    }
}
