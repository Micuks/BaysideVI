//! Minimal x86-64 inline detour helper for fixed-build title hooks.
//!
//! Copies a verified, RIP-independent function prologue into an executable
//! trampoline page followed by an absolute jump back to `target + prologue.len()`,
//! then overwrites `target` with a 14-byte `jmp [rip+0]; dq detour`.

use std::ffi::c_void;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const ABS_JMP_LEN: usize = 14;

struct TrampolinePool {
    base: *mut u8,
    used: usize,
    cap: usize,
}

// SAFETY: only accessed under `POOL`'s Mutex.
unsafe impl Send for TrampolinePool {}

static POOL: Mutex<TrampolinePool> = Mutex::new(TrampolinePool {
    base: std::ptr::null_mut(),
    used: 0,
    cap: 0,
});

/// Writes `ff 25 00 00 00 00 <u64 target>` (14 bytes) at `dst`.
unsafe fn write_abs_jmp(dst: *mut u8, target: usize) {
    let mut patch = [0u8; ABS_JMP_LEN];
    patch[0] = 0xFF;
    patch[1] = 0x25;
    patch[6..14].copy_from_slice(&(target as u64).to_le_bytes());
    // SAFETY: caller ensures `dst` is writable for 14 bytes.
    unsafe { std::ptr::copy_nonoverlapping(patch.as_ptr(), dst, ABS_JMP_LEN) };
}

fn alloc_trampoline(bytes: usize) -> Result<*mut u8> {
    let aligned = bytes.next_multiple_of(16);
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pool.base.is_null() || pool.used + aligned > pool.cap {
        let cap = 4096usize;
        // SAFETY: reserving a single private RWX page for detour trampolines.
        let mem = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                cap,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        };
        if mem.is_null() {
            bail!("VirtualAlloc failed for detour trampoline page");
        }
        pool.base = mem.cast::<u8>();
        pool.used = 0;
        pool.cap = cap;
    }
    // SAFETY: within the allocated trampoline page.
    let out = unsafe { pool.base.add(pool.used) };
    pool.used += aligned;
    Ok(out)
}

/// Installs an inline detour at `target`, verifying that the leading bytes
/// match `expected_prologue` (must be >= 14 bytes and contain no RIP-relative
/// instructions). Returns the callable trampoline address for invoking the
/// original function.
///
/// # Safety
/// `target` must point to a valid function entry in the loaded title image
/// before execution starts, and `detour` must have the exact same ABI.
pub(super) unsafe fn install(
    name: &str,
    target: *mut u8,
    expected_prologue: &[u8],
    detour: usize,
) -> Result<usize> {
    if expected_prologue.len() < ABS_JMP_LEN {
        bail!("{name}: prologue shorter than {ABS_JMP_LEN} bytes");
    }
    // SAFETY: caller guarantees `target` is readable code in the title image.
    let actual = unsafe { std::slice::from_raw_parts(target, expected_prologue.len()) };
    if actual != expected_prologue {
        bail!(
            "{name}: prologue mismatch at {target:p} (got {:02x?}, expected {:02x?})",
            actual,
            expected_prologue
        );
    }

    let tramp_len = expected_prologue.len() + ABS_JMP_LEN;
    let tramp = alloc_trampoline(tramp_len).with_context(|| format!("trampoline for {name}"))?;
    // SAFETY: `tramp` is RWX with room for `tramp_len` bytes.
    unsafe {
        std::ptr::copy_nonoverlapping(expected_prologue.as_ptr(), tramp, expected_prologue.len());
        write_abs_jmp(
            tramp.add(expected_prologue.len()),
            (target as usize) + expected_prologue.len(),
        );
    }

    let mut old_protect = 0u32;
    // SAFETY: temporarily making the target prologue writable to patch in the jump.
    let ok = unsafe {
        VirtualProtect(
            target.cast::<c_void>(),
            expected_prologue.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old_protect,
        )
    };
    if ok == 0 {
        bail!("{name}: VirtualProtect(RWX) failed at {target:p}");
    }

    // SAFETY: `target` is now RWX for `expected_prologue.len()` >= 14 bytes.
    unsafe {
        write_abs_jmp(target, detour);
        for i in ABS_JMP_LEN..expected_prologue.len() {
            *target.add(i) = 0x90; // NOP pad remaining prologue bytes
        }
        let mut _ignored = 0u32;
        let _ = VirtualProtect(
            target.cast::<c_void>(),
            expected_prologue.len(),
            old_protect,
            &mut _ignored,
        );
        let _ = FlushInstructionCache(
            GetCurrentProcess(),
            target.cast::<c_void>(),
            expected_prologue.len(),
        );
        let _ = FlushInstructionCache(GetCurrentProcess(), tramp.cast::<c_void>(), tramp_len);
    }

    Ok(tramp as usize)
}
