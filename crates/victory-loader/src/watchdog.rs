//! The title's own hang watchdog, disarmed by default.
//!
//! The title runs a watchdog thread that ends the process on purpose when
//! its main thread has not advanced for about 30 one-second ticks: a handler
//! it calls, and a fallback right after the call (`mov dword ptr [0], 0;
//! int3`). On the console the main thread always ticks; on a PC the first run
//! translates shaders and builds the pipeline set for minutes, and the thread
//! that would tick is the one waiting for it, so the game ends itself a few
//! minutes into its first start. That is the failure LARP's "tap the
//! heartbeat" exists for (see the read-through of it), and the reason the
//! disarm is now the default: the call and its fallback are jumped over and
//! the handler's deliberate fault is made a NOP, so the loop takes its normal
//! path instead.
//!
//! `VICTORY_NO_WATCHDOG=0` (or `off`) keeps the title's own watchdog for a
//! session that wants it; every other value, and unset, disarms it. Offsets are
//! the retail build's (`game_scarlett_master.exe` 1.0.2.1, build
//! `b99f876b74d4a77f`); another build's bytes are left alone.

use crate::frame_rate::Patched;

/// The retail title build these offsets belong to (first 16 hex digits).
const SUPPORTED_BUILD: &str = "b99f876b74d4a77f";

/// One 5-11 byte site: the bytes expected there, and what to put instead.
struct Site {
    at: usize,
    what: &'static str,
    bytes: &'static [u8],
    replacement: &'static [u8],
}

/// The watchdog's two places, ported from the foxhound family's hooks.
const WATCHDOG: &[Site] = &[
    Site {
        at: 0x2215c27,
        what: "watchdog: skip the call and the fallback fault",
        // mov rax, [rip + disp32] (the handler pointer)
        bytes: &[0x48, 0x8B, 0x05, 0x1A, 0x07, 0xFA, 0x04],
        // jmp +0x18 (to the loop's normal continuation), then NOPs
        replacement: &[0xEB, 0x18, 0x90, 0x90, 0x90, 0x90, 0x90],
    },
    Site {
        at: 0x23cf683,
        what: "watchdog: handler's deliberate fault",
        bytes: &[0xC7, 0x04, 0x25, 0, 0, 0, 0, 0x21, 0xD4, 0x8B, 0x4D],
        // an eleven-byte NOP
        replacement: &[0x66, 0x66, 0x2E, 0x0F, 0x1F, 0x84, 0, 0, 0, 0, 0],
    },
];

/// Whether the patches go in: everything but `0`/`off`/`false`/`no`, and
/// unset. Takes the value so a test can say it.
///
/// The default is on because a first run's shader translation and pipeline
/// build take longer than the title's ~30 s hang limit, and the run would die
/// at the loading screen with no useful message.
pub(crate) fn requested(value: Option<&std::ffi::OsStr>) -> bool {
    !value
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// Whether this run asks for the patches.
fn asked() -> bool {
    requested(std::env::var_os("VICTORY_NO_WATCHDOG").as_deref())
}

/// Writes `site` into the image of `size` bytes at `base`, if its bytes are
/// the expected ones.
///
/// # Safety
///
/// `base..base + size` is a mapped image, and no title thread runs yet.
#[cfg(windows)]
unsafe fn write_site(base: usize, size: usize, site: &Site) -> Patched {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let len = site.bytes.len();
    if len != site.replacement.len() {
        return Patched::Failed("replacement length differs");
    }
    if site.at.checked_add(len).is_none_or(|end| end > size) {
        return Patched::Failed("outside the image");
    }
    let at = base + site.at;
    // SAFETY: `at..at+len` is inside the mapped image, checked above.
    let there = unsafe { std::slice::from_raw_parts(at as *const u8, len) };
    if there != site.bytes {
        return Patched::Differs;
    }
    let mut old = 0;
    // SAFETY: `at..at+len` lies inside the mapped image, and nothing of the
    // title runs yet.
    unsafe {
        if VirtualProtect(at as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Patched::Failed("Windows would not make it writable");
        }
        std::ptr::copy_nonoverlapping(site.replacement.as_ptr(), at as *mut u8, len);
        VirtualProtect(at as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, len);
    }
    Patched::Done
}

/// Applies every site whose bytes match. Returns how many applied.
///
/// # Safety
///
/// `base..base + size` is the mapped image of `hash`, and nothing of the
/// title runs yet.
#[cfg(windows)]
unsafe fn apply_sites(base: usize, size: usize, hash: &str, sites: &[Site]) -> usize {
    if !hash.starts_with(SUPPORTED_BUILD) {
        return 0;
    }
    let mut applied = 0;
    for site in sites {
        // SAFETY: forwarded from this function's contract.
        match unsafe { write_site(base, size, site) } {
            Patched::Done => {
                tracing::info!(what = site.what, "title watchdog: disarmed");
                applied += 1;
            }
            Patched::Differs => {
                tracing::warn!(what = site.what, "title watchdog: not patched, the bytes there are not the ones expected (another build?)");
            }
            Patched::Failed(why) => {
                tracing::warn!(what = site.what, why, "title watchdog: not patched");
            }
        }
    }
    applied
}

/// Disarms the title's hang watchdog when `VICTORY_NO_WATCHDOG` asks for it
/// and `hash` is the supported build. Returns how many sites were patched.
///
/// # Safety
///
/// `base..base + size` is the mapped image of `hash`, and nothing of the
/// title runs yet.
#[cfg(windows)]
pub unsafe fn apply_asked(base: usize, size: usize, hash: &str) -> usize {
    if !asked() {
        return 0;
    }
    // SAFETY: forwarded from this function's contract.
    unsafe { apply_sites(base, size, hash, WATCHDOG) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_patch_is_on_unless_the_title_watchdog_is_asked_for() {
        use std::ffi::OsStr;
        assert!(requested(None), "a first run's build takes longer than the title's 30 s");
        assert!(requested(Some(OsStr::new("1"))));
        assert!(requested(Some(OsStr::new("yes"))));
        for off in ["0", "off", "FALSE", " no "] {
            assert!(!requested(Some(OsStr::new(off))), "{off:?} keeps the title's watchdog");
        }
    }

    #[test]
    fn every_site_keeps_its_length() {
        assert_eq!(WATCHDOG.len(), 2);
        for site in WATCHDOG {
            assert!(!site.bytes.is_empty());
            assert_eq!(site.bytes.len(), site.replacement.len(), "{}", site.what);
        }
    }

    #[cfg(windows)]
    #[test]
    fn another_build_is_left_alone() {
        // SAFETY: the hash check returns before `base` is touched.
        assert_eq!(unsafe { apply_sites(0, 0, "other-build", WATCHDOG) }, 0);
    }
}
