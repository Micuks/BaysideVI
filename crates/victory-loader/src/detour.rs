//! Five-byte x86-64 inline detours with RIP-relative displacement relocation.
//!
//! ```text
//! function:  jmp relay              ; E9 rel32, over its first instructions
//! relay:     jmp [rip+0]; <hook>    ; FF 25 00000000, imm64
//! original:  <the instructions the jump displaced>
//!            jmp [rip+0]; <function + their length>
//! ```
//!
//! Each detour verifies the exact displaced prologue bytes before writing
//! anything so a different title build is refused cleanly without crashing.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// `jmp [rip+0]`, followed by the 64-bit absolute target address.
const JUMP: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];
const JUMP_LEN: usize = JUMP.len() + 8;
/// Maximum displaced prologue bytes (a 5-byte jump can end inside a 15-byte insn).
const MAX_DISPLACED: usize = 19;
/// Per-detour slot size inside a relay page: relay + displaced + jump back.
const SLOT: usize = (JUMP_LEN + MAX_DISPLACED + JUMP_LEN).next_multiple_of(16);
const PAGE: usize = 0x1000;
/// Maximum distance from a target function to reuse an existing relay page.
const REACH: usize = 0x6000_0000;

/// Allocated relay pages and bytes used in each.
static PAGES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

#[derive(Debug, thiserror::Error)]
pub enum DetourError {
    #[error("a detour displaces 5 to {MAX_DISPLACED} bytes, not {0}")]
    Length(usize),
    #[error("a RIP-relative displacement at offset {0} lies outside the displaced bytes")]
    Displacement(usize),
    #[error("the code at {0:#x} does not match the expected prologue bytes")]
    OtherCode(usize),
    #[error("no free trampoline page near {0:#x}")]
    NoRoom(usize),
    #[error("{0:#x} is out of reach of a 32-bit relative displacement")]
    Reach(usize),
    #[error("VirtualProtect failed at {0:#x}")]
    Protect(usize),
}

/// Installs an inline detour at `target`, verifying that its leading bytes
/// match `displaced`, relocating any 32-bit RIP-relative displacements at
/// `rip_relative`, storing the callable trampoline in `original`, and writing
/// the 5-byte `jmp rel32` to `hook`.
///
/// # Safety
/// `target` must point to the start of a mapped function whose first
/// `displaced.len()` bytes are whole instructions with no internal branch
/// targets or relative branches, `hook` must match the function's ABI, and
/// no thread may be executing `target` while patching.
pub unsafe fn detour(
    target: usize,
    displaced: &[u8],
    rip_relative: &[usize],
    hook: usize,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    let len = displaced.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    if let Some(&at) = rip_relative.iter().find(|&&at| at + 4 > len) {
        return Err(DetourError::Displacement(at));
    }
    // SAFETY: mapped code, by caller contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != displaced {
        return Err(DetourError::OtherCode(target));
    }
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let serves = |&(page, used): &(usize, usize)| page.abs_diff(target) <= REACH && used + SLOT <= PAGE;
    let index = match pages.iter().position(serves) {
        Some(index) => index,
        None => {
            let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
            pages.push((page as usize, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[index];
    let relay = page + used;
    let copy = relay + JUMP_LEN;

    let mut code = Vec::with_capacity(SLOT);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    code.extend_from_slice(displaced);
    for &at in rip_relative {
        let field = JUMP_LEN + at;
        let old = i32::from_le_bytes(code[field..field + 4].try_into().expect("four bytes"));
        let aimed = (target + at + 4).wrapping_add_signed(old as isize);
        let new = i32::try_from(aimed as i64 - (copy + at + 4) as i64)
            .map_err(|_| DetourError::Reach(aimed))?;
        code[field..field + 4].copy_from_slice(&new.to_le_bytes());
    }
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&((target + len) as u64).to_le_bytes());
    let jump = i32::try_from(relay as i64 - (target + 5) as i64)
        .map_err(|_| DetourError::Reach(relay))?;

    // SAFETY: relay page and target function entry made temporarily RWX,
    // flushed from instruction cache, and restored before returning.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(page));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
        pages[index].1 = used + SLOT;
        original.store(copy, Ordering::Release);

        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let entry = std::slice::from_raw_parts_mut(target as *mut u8, len);
        entry[0] = 0xE9;
        entry[1..5].copy_from_slice(&jump.to_le_bytes());
        entry[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree};

    #[test]
    fn detour_verifies_bytes_and_relocates_trampoline() {
        // Build a tiny executable function: `mov rax, rcx; add rax, 7; ret` (8 bytes).
        // 48 89 C8 (mov rax, rcx), 48 83 C0 07 (add rax, 7), C3 (ret)
        const BODY: [u8; 8] = [0x48, 0x89, 0xC8, 0x48, 0x83, 0xC0, 0x07, 0xC3];
        static ORIG: AtomicUsize = AtomicUsize::new(0);
        extern "system" fn hook_fn(x: u64) -> u64 {
            let orig: extern "system" fn(u64) -> u64 =
                unsafe { std::mem::transmute(ORIG.load(Ordering::Acquire)) };
            orig(x) * 2
        }
        // SAFETY: private executable test page freed at end of test.
        unsafe {
            let mem = VirtualAlloc(std::ptr::null(), PAGE, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE);
            assert!(!mem.is_null());
            std::ptr::copy_nonoverlapping(BODY.as_ptr(), mem.cast::<u8>(), BODY.len());
            let mut old = 0u32;
            VirtualProtect(mem, PAGE, PAGE_EXECUTE_READ, &mut old);

            // Wrong expected bytes must be refused without touching code.
            let bad = detour(mem as usize, &[0x90; 7], &[], hook_fn as *const () as usize, &ORIG);
            assert!(matches!(bad, Err(DetourError::OtherCode(_))));

            // Valid 7-byte prologue (`mov rax, rcx; add rax, 7`).
            detour(mem as usize, &BODY[..7], &[], hook_fn as *const () as usize, &ORIG).unwrap();
            let f: extern "system" fn(u64) -> u64 = std::mem::transmute(mem);
            assert_eq!(f(10), 34); // (10 + 7) * 2

            VirtualFree(mem, 0, MEM_RELEASE);
        }
    }
}
