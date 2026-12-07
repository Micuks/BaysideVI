//! Title hooks feeding event-driven UMA final ranges (`victory_hle::finals`):
//!
//! 1. **Streamed chunks (`StreamedChunks`)**: hooks the streaming pager's chunk
//!    placement, chunk/map releases, and the three vertex-copy fill functions so
//!    physical streamed chunks are copied once per placement/fill generation and
//!    then bypass `GetWriteWatch` and page guards until released.
//! 2. **Write-combined heap write windows (`WcHeapWrites`)**: hooks `tex_lock`,
//!    `tex_unlock`, `gbuf_release_parts`, and `gbuf_release` so buffers in the
//!    write-combined heap are final between write-lock close and next write-lock
//!    open (or release).
//!
//! Safety: every detour verifies exact prologue bytes before patching and checks
//! bounds against `size_of_image`, so a different title binary is safely skipped.
//! Release/lock hooks are always installed before placement/unlock hooks; if any
//! release or lock detour fails, the corresponding placement/unlock hook is
//! skipped so no range can ever get stuck final.

use std::sync::atomic::{AtomicUsize, Ordering};

use victory_hle::finals::{self, StreamWindows};
use victory_loader::detour;

struct Site {
    name: &'static str,
    rva: usize,
    entry: &'static [u8],
    rip_relative: &'static [usize],
}

// Streaming pager globals (window A CPU base, window size, window B GPU base).
const WINDOW_A_RVA: usize = 0x9E1_DAC0;
const WINDOW_SIZE_RVA: usize = 0x9E1_DAC8;
const WINDOW_B_RVA: usize = 0x9E1_DAD0;

const STREAM_PLACE: Site = Site {
    name: "xmem_pager_writeback_ranges_if_unaliased_q",
    rva: 0x50F_75C0,
    entry: &[0x48, 0x8B, 0x05, 0xF9, 0x64, 0xD2, 0x04],
    rip_relative: &[3],
};
const STREAM_RELEASE: Site = Site {
    name: "xmem_stream_free_single_chunk_q",
    rva: 0x4F8_EB60,
    entry: &[0x48, 0x81, 0xEC, 0x98, 0x00, 0x00, 0x00],
    rip_relative: &[],
};
const STREAM_RELEASE_MAP: Site = Site {
    name: "xmem_resource_map_release_q",
    rva: 0x4F8_EA40,
    entry: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53],
    rip_relative: &[],
};
const VERTEX_COPY_FILLS: [Site; 3] = [
    Site {
        name: "gbuf_vertex_copy_fill_q",
        rva: 0x9B_1CC0,
        entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54],
        rip_relative: &[],
    },
    Site {
        name: "gbuf_vertex_copy_fill_from_editor_q",
        rva: 0xF8_33E0,
        entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54],
        rip_relative: &[],
    },
    Site {
        name: "gbuf_vertex_copy_fill_b_q",
        rva: 0x336_1680,
        entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54],
        rip_relative: &[],
    },
];

const WC_LOCK: Site = Site {
    name: "tex_lock",
    rva: 0x512_1690,
    entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
    rip_relative: &[],
};
const WC_UNLOCK: Site = Site {
    name: "tex_unlock",
    rva: 0x4E8_ABE0,
    entry: &[0x49, 0x89, 0xC8, 0x48, 0x8B, 0x49, 0x10],
    rip_relative: &[],
};
const WC_RELEASE_PARTS: Site = Site {
    name: "gbuf_release_parts",
    rva: 0x4FA_FE10,
    entry: &[0x56, 0x48, 0x83, 0xEC, 0x20],
    rip_relative: &[],
};
const WC_RELEASE_BUFFER: Site = Site {
    name: "gbuf_release",
    rva: 0x4FA_FDB0,
    entry: &[0x56, 0x48, 0x83, 0xEC, 0x40],
    rip_relative: &[],
};

// Trampolines to the displaced originals.
static ORIG_STREAM_PLACE: AtomicUsize = AtomicUsize::new(0);
static ORIG_STREAM_RELEASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_STREAM_RELEASE_MAP: AtomicUsize = AtomicUsize::new(0);
static ORIG_VERTEX_FILLS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
static WINDOW_GLOBALS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

static ORIG_WC_LOCK: AtomicUsize = AtomicUsize::new(0);
static ORIG_WC_UNLOCK: AtomicUsize = AtomicUsize::new(0);
static ORIG_WC_RELEASE_PARTS: AtomicUsize = AtomicUsize::new(0);
static ORIG_WC_RELEASE_BUFFER: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn pager_windows() -> StreamWindows {
    // SAFETY: addresses in the mapped title image stored before any detour ran.
    let read = |i: usize| unsafe { (WINDOW_GLOBALS[i].load(Ordering::Relaxed) as *const usize).read_volatile() };
    StreamWindows { cpu: read(0), size: read(1), gpu: read(2) }
}

/// Reads the physical chunks `(destination_in_window_a, size)` from a title
/// resource map (`+0` u8 virtuals, `+1` u8 physicals, `+16` 24-byte chunks).
///
/// # Safety
/// `map` must be a valid non-null resource map passed by the title.
unsafe fn physical_chunks(map: *const u8) -> Vec<(usize, usize)> {
    // SAFETY: caller guarantees `map` is a live title resource map.
    unsafe {
        let virtuals = usize::from(map.read());
        let physicals = usize::from(map.add(1).read());
        (virtuals..virtuals + physicals)
            .map(|i| {
                let chunk = map.add(16 + 24 * i).cast::<u64>();
                (chunk.add(1).read_unaligned() as usize, chunk.add(2).read_unaligned() as usize)
            })
            .collect()
    }
}

/// Reads `(mem_flags, memory, len)` from a title `rage_gpu_buffer` header.
///
/// # Safety
/// `resource` must be a valid non-null title resource object.
unsafe fn read_buffer_header(resource: *const u8) -> (u16, usize, usize) {
    // SAFETY: caller guarantees `resource` is a live title resource header.
    unsafe {
        let count = resource.add(8).cast::<u32>().read_unaligned() as usize;
        let stride = (resource.add(0xC).cast::<u16>().read_unaligned() & 0xFFF) as usize;
        let mem_flags = resource.add(0x10).cast::<u16>().read_unaligned();
        let memory = resource.add(0x18).cast::<u64>().read_unaligned() as usize;
        (mem_flags, memory, count.saturating_mul(stride))
    }
}

extern "system" fn hook_stream_place(map: *const u8) {
    // SAFETY: trampoline stored by `detour::detour` before activation.
    let original: extern "system" fn(*const u8) =
        unsafe { std::mem::transmute(ORIG_STREAM_PLACE.load(Ordering::Acquire)) };
    original(map);
    if !map.is_null() {
        // SAFETY: `map` is the live resource map passed by the title.
        let chunks = unsafe { physical_chunks(map) };
        finals::streamed_placed(pager_windows(), &chunks);
    }
}

extern "system" fn hook_stream_release(address: u64, size: u64, is_physical: u64) -> u64 {
    // SAFETY: trampoline stored by `detour::detour` before activation.
    let original: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(ORIG_STREAM_RELEASE.load(Ordering::Acquire)) };
    if is_physical & 0xff != 0 {
        finals::streamed_released(pager_windows(), address as usize, size as usize);
    }
    original(address, size, is_physical)
}

extern "system" fn hook_stream_release_map(manager: usize, map: *const u8) -> u64 {
    // SAFETY: trampoline stored by `detour::detour` before activation.
    let original: extern "system" fn(usize, *const u8) -> u64 =
        unsafe { std::mem::transmute(ORIG_STREAM_RELEASE_MAP.load(Ordering::Acquire)) };
    if !map.is_null() {
        // SAFETY: `map` is the live resource map passed by the title.
        let to_release: Vec<(usize, usize)> = unsafe { physical_chunks(map) }
            .into_iter()
            .filter(|&(address, _)| address != 0)
            .collect();
        if !to_release.is_empty() {
            finals::streamed_released_batch(pager_windows(), &to_release);
        }
    }
    original(manager, map)
}

fn vertex_copy_filled<const N: usize>(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    // SAFETY: trampoline stored by `detour::detour` before activation.
    let original: extern "system" fn(u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(ORIG_VERTEX_FILLS[N].load(Ordering::Acquire)) };
    let result = original(owner, b, c, d);
    if owner != 0 {
        // SAFETY: `owner` is live for this call; `owner + 32` is its current
        // copy (0 if none), `copy + 32` is its vertex buffer object (0 if none).
        let (memory, len) = unsafe {
            let copy = (owner as *const u8).add(32).cast::<usize>().read_unaligned();
            let buffer = if copy == 0 { 0 } else { (copy as *const u8).add(32).cast::<usize>().read_unaligned() };
            if buffer == 0 {
                (0, 0)
            } else {
                let (_, memory, len) = read_buffer_header(buffer as *const u8);
                (memory, len)
            }
        };
        if memory != 0 && len != 0 {
            finals::streamed_filled(pager_windows(), memory, len);
        }
    }
    result
}

extern "system" fn hook_vertex_fill_0(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    vertex_copy_filled::<0>(owner, b, c, d)
}

extern "system" fn hook_vertex_fill_1(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    vertex_copy_filled::<1>(owner, b, c, d)
}

extern "system" fn hook_vertex_fill_2(owner: u64, b: u64, c: u64, d: u64) -> u64 {
    vertex_copy_filled::<2>(owner, b, c, d)
}

extern "system" fn hook_wc_lock(lock: *mut u8) -> u64 {
    // SAFETY: trampoline stored by `detour::detour` before activation.
    let original: extern "system" fn(*mut u8) -> u64 =
        unsafe { std::mem::transmute(ORIG_WC_LOCK.load(Ordering::Acquire)) };
    let result = original(lock);
    if (result & 0xff) != 0 && !lock.is_null() {
        // SAFETY: `lock` is a live `rage_tex_lock` populated by `tex_lock`.
        let (ptr, size, mode) = unsafe {
            (
                lock.cast::<u64>().read_unaligned() as usize,
                lock.add(0x18).cast::<u32>().read_unaligned() as usize,
                lock.add(0x3C).read(),
            )
        };
        finals::wc_locked(ptr, size, mode);
    }
    result
}

extern "system" fn hook_wc_unlock(lock: *mut u8) -> u64 {
    // SAFETY: trampoline stored by `detour::detour` before activation.
    let original: extern "system" fn(*mut u8) -> u64 =
        unsafe { std::mem::transmute(ORIG_WC_UNLOCK.load(Ordering::Acquire)) };
    if !lock.is_null() {
        // SAFETY: `lock` is a live `rage_tex_lock` passed to `tex_unlock`.
        let (ptr, size, mode, resource) = unsafe {
            (
                lock.cast::<u64>().read_unaligned() as usize,
                lock.add(0x18).cast::<u32>().read_unaligned() as usize,
                lock.add(0x3C).read(),
                lock.add(0x30).cast::<u64>().read_unaligned() as *const u8,
            )
        };
        let (origin, origin_len) = if !resource.is_null() {
            // SAFETY: non-null resource pointer inside the live lock.
            let (mem_flags, memory, len) = unsafe { read_buffer_header(resource) };
            let is_texture = (mem_flags & 0x1F80) == 0x980;
            let owned_wc = (mem_flags & 4) != 0 && (mem_flags & 3) <= 1;
            if !is_texture && owned_wc { (memory, len) } else { (0, 0) }
        } else {
            (0, 0)
        };
        finals::wc_unlocking(ptr, size, mode, origin, origin_len);
    }
    original(lock)
}

extern "system" fn hook_wc_release_parts(parts: *const u8) -> u64 {
    // SAFETY: trampoline stored by `detour::detour` before activation.
    let original: extern "system" fn(*const u8) -> u64 =
        unsafe { std::mem::transmute(ORIG_WC_RELEASE_PARTS.load(Ordering::Acquire)) };
    if !parts.is_null() {
        // SAFETY: `parts` is a live buffer-parts record passed by the title.
        let memory = unsafe { parts.add(0x18).cast::<u64>().read_unaligned() as usize };
        if memory != 0 {
            finals::wc_released(memory, 0);
        }
    }
    original(parts)
}

extern "system" fn hook_wc_release_buffer(buffer: *const u8) -> u64 {
    // SAFETY: trampoline stored by `detour::detour` before activation.
    let original: extern "system" fn(*const u8) -> u64 =
        unsafe { std::mem::transmute(ORIG_WC_RELEASE_BUFFER.load(Ordering::Acquire)) };
    if !buffer.is_null() {
        // SAFETY: `buffer` is a live `rage_gpu_buffer` passed by the title.
        let (_, memory, len) = unsafe { read_buffer_header(buffer) };
        if memory != 0 {
            finals::wc_released(memory, len);
        }
    }
    original(buffer)
}

/// Installs a single detour after verifying bounds against `size_of_image`.
unsafe fn install_site(
    base: usize,
    size_of_image: usize,
    site: &Site,
    hook: usize,
    original: &AtomicUsize,
) -> bool {
    if site.rva.checked_add(site.entry.len()).is_none_or(|end| end > size_of_image) {
        tracing::warn!(
            site = site.name,
            rva = format_args!("{:#x}", site.rva),
            "uma_hooks: site outside image bounds (different title build?)"
        );
        return false;
    }
    // SAFETY: caller guarantees the image is mapped at `base` and no title thread is running.
    match unsafe { detour::detour(base + site.rva, site.entry, site.rip_relative, hook, original) } {
        Ok(()) => {
            tracing::debug!(site = site.name, rva = format_args!("{:#x}", site.rva), "uma_hooks: detour placed");
            true
        }
        Err(e) => {
            tracing::warn!(
                site = site.name,
                rva = format_args!("{:#x}", site.rva),
                "uma_hooks: detour skipped: {e}"
            );
            false
        }
    }
}

/// Installs the event-driven UMA final-range hooks in the mapped title image
/// before any title code runs. Safe no-op when `VICTORY_FINALS=0` or when a
/// different executable is loaded.
///
/// # Safety
/// The title image at `[base, base + size_of_image)` must remain mapped for the
/// process lifetime, and no title thread may be executing its code yet.
pub unsafe fn install(base: usize, size_of_image: usize) {
    if !finals::on() {
        return;
    }

    // 1. Streamed chunks: verify globals fit, install releases first, then
    //    fills and placement.
    let mut streamed_ok = false;
    let globals_fit = [WINDOW_A_RVA, WINDOW_SIZE_RVA, WINDOW_B_RVA]
        .iter()
        .all(|&rva| rva.checked_add(8).is_some_and(|end| end <= size_of_image));
    if globals_fit {
        for (slot, rva) in WINDOW_GLOBALS.iter().zip([WINDOW_A_RVA, WINDOW_SIZE_RVA, WINDOW_B_RVA]) {
            slot.store(base + rva, Ordering::Relaxed);
        }
        // SAFETY: forwarded from caller.
        let r1 = unsafe {
            install_site(
                base,
                size_of_image,
                &STREAM_RELEASE,
                hook_stream_release as *const () as usize,
                &ORIG_STREAM_RELEASE,
            )
        };
        // SAFETY: forwarded from caller.
        let r2 = unsafe {
            install_site(
                base,
                size_of_image,
                &STREAM_RELEASE_MAP,
                hook_stream_release_map as *const () as usize,
                &ORIG_STREAM_RELEASE_MAP,
            )
        };
        let fill_hooks = [
            hook_vertex_fill_0 as *const () as usize,
            hook_vertex_fill_1 as *const () as usize,
            hook_vertex_fill_2 as *const () as usize,
        ];
        let mut fills_ok = 0usize;
        for ((site, hook), orig) in VERTEX_COPY_FILLS.iter().zip(fill_hooks).zip(&ORIG_VERTEX_FILLS) {
            // SAFETY: forwarded from caller.
            if unsafe { install_site(base, size_of_image, site, hook, orig) } {
                fills_ok += 1;
            }
        }
        if r1 && r2 {
            // SAFETY: forwarded from caller.
            streamed_ok = unsafe {
                install_site(
                    base,
                    size_of_image,
                    &STREAM_PLACE,
                    hook_stream_place as *const () as usize,
                    &ORIG_STREAM_PLACE,
                )
            };
        } else {
            tracing::warn!("uma_hooks: streamed release detour(s) failed; skipping placement hook");
        }
        if streamed_ok {
            tracing::info!(
                fills = fills_ok,
                "uma_hooks: streamed-chunk final ranges active (VICTORY_FINALS=1)"
            );
        }
    }

    // 2. Write-combined heap write windows (opt-in via VICTORY_FINALS_WCHEAP=1):
    //    install releases + lock first, then unlock ONLY if all three succeeded.
    let wc_ok = if finals::wcheap_on() {
        // SAFETY: forwarded from caller.
        let wc_rel_parts = unsafe {
            install_site(
                base,
                size_of_image,
                &WC_RELEASE_PARTS,
                hook_wc_release_parts as *const () as usize,
                &ORIG_WC_RELEASE_PARTS,
            )
        };
        // SAFETY: forwarded from caller.
        let wc_rel_buf = unsafe {
            install_site(
                base,
                size_of_image,
                &WC_RELEASE_BUFFER,
                hook_wc_release_buffer as *const () as usize,
                &ORIG_WC_RELEASE_BUFFER,
            )
        };
        // SAFETY: forwarded from caller.
        let wc_lock = unsafe {
            install_site(
                base,
                size_of_image,
                &WC_LOCK,
                hook_wc_lock as *const () as usize,
                &ORIG_WC_LOCK,
            )
        };
        let ok = if wc_rel_parts && wc_rel_buf && wc_lock {
            // SAFETY: forwarded from caller.
            unsafe {
                install_site(
                    base,
                    size_of_image,
                    &WC_UNLOCK,
                    hook_wc_unlock as *const () as usize,
                    &ORIG_WC_UNLOCK,
                )
            }
        } else {
            tracing::warn!("uma_hooks: wc-heap release/lock detour(s) failed; skipping unlock hook");
            false
        };
        if ok {
            tracing::info!("uma_hooks: write-combined heap final ranges active (VICTORY_FINALS_WCHEAP=1)");
        }
        ok
    } else {
        false
    };
    if streamed_ok || wc_ok {
        println!(
            "uma finals: streamed={} wc-heap={} (VICTORY_FINALS=0 to disable)",
            if streamed_ok { "on" } else { "off" },
            if wc_ok { "on" } else { "off" }
        );
    }
}
