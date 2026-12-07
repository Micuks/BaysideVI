//! Direct 1:1 mouse camera (`VICTORY_MOUSE_CAMERA=direct|native|1`), for title
//! build 1.0.2.1 (RVAs from the preferred base `0x1_4000_0000`). Off by
//! default: the mouse then keeps turning the right stick, exactly as today.
//!
//! Ported from gamingwithhomie/larp mousehook.rs (GPL-3.0-or-later), itself
//! from Darner (TrustNo1).
//!
//! What it does: hooks `look_pull` (`image + 0x00e4_e3d0`, prologue
//! `41 57 41 56 56 57 55 53`), the one consumer that fills the title's
//! `LookInputBlock` radian deltas `[block + 0x00]` (heading) and
//! `[block + 0x04]` (pitch), with the zoom scale at `[block + 0x30]` /
//! `[block + 0x34]`. On return from it, the raw mouse motion accumulated
//! since the last call, times the sensitivity and the title's own zoom, is
//! added to those deltas: no stick, no dead zone, no smoothing, no
//! acceleration. While the weapon / radio wheel is open, or the title has not
//! asked for the camera recently (menus, the map, loading), the mouse stays on
//! the right stick. Nothing is hooked unless the build hash and the hook's
//! prologue bytes match.
//!
//! Raw counts: the KB+M layer (`VICTORY_KBM_GTA=1`) already captures the mouse
//! with a pointer anchor (`gameinput::host`) and hands the per-poll cursor
//! deltas to the stick's smoothing filter. This module gets those same raw
//! counts and, while the direct camera is live, the stand-in pad's right stick
//! reads zero instead: the camera takes the motion *instead* of the stick.
//! They are cursor-position deltas, so the Windows pointer speed / "enhance
//! pointer precision" setting applies to them before they arrive (upstream
//! adds Raw Input's unaccelerated device counts); the layer itself adds no
//! smoothing, dead zone or acceleration.
//!
//! HUD gating: the title globals below are the ones upstream reads to know
//! whether the radial wheel or a pause/shop/frontend menu is up. We read them
//! through `ReadProcessMemory` (the helper style the cheats code uses) rather
//! than dereferencing title memory directly, and every read is fallible. The
//! module is deliberately fail-safe: if any flag, the local player or the HUD
//! table cannot be read, the wheel is treated as "may be open" and the mouse
//! stays on the stick. A title build we do not know is refused before any of
//! this runs.
//!
//! One title call per motion: both of the title's look cameras call
//! `look_pull`; a second camera that asks within [`BLEND_US`] of the first
//! gets the same motion again, so the two views agree. Motion gathered while
//! the camera was not asked for is dropped rather than delivered late, so the
//! view never jumps when a menu or the wheel closes.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use victory_loader::callhook::{self, Regs};

/// The image, once the look hook is in (0: not hooked).
static BASE: AtomicUsize = AtomicUsize::new(0);
/// The after stub the hooked function returns to (see `callhook`).
static AFTER: AtomicUsize = AtomicUsize::new(0);
/// Cached "wheel or menu may be open" flag, refreshed on the 8 ms input poll
/// so `look_returned` avoids walking the HUD table on the camera thread.
static RADIAL_WHEEL_CACHED: AtomicBool = AtomicBool::new(false);
static RADIAL_WHEEL_CACHED_US: AtomicU64 = AtomicU64::new(0);
/// Mouse counts not yet given to the camera.
static CAM: Motion = Motion::empty();
/// The last hand-out, and when the title last asked for the camera.
static HANDOUT: Mutex<Handout> = Mutex::new(Handout::empty());
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The title's look function (`FUN_140e4e3d0`), image offset.
const LOOK_PULL: usize = 0x00e4_e3d0;
/// `push r15 ; push r14 ; push rsi ; push rdi ; push rbp ; push rbx`.
const LOOK_PULL_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];

/// BLAKE3 of the original executable of the one build whose offsets these
/// are (same value as the prompts hook's `SUPPORTED` in `run.rs`).
const SUPPORTED_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

// Title globals, image offsets (preferred base `0x1_4000_0000`).
const ENGINE_TIME_MS: usize = 0x0abb_ef40;
const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const LOCAL_PLAYER: usize = 0x0ab5_6e38;
const UI_HUD_MGR: usize = 0x0999_abd8;
const HUD_STD_STATE_VFN: usize = 0x04df_8430;

/// `joaat("hud_quick_select")`: the weapon / equipment / radio wheel.
const HUD_QUICK_SELECT: u32 = 0x2c79_0e9c;
/// `joaat("pause_menu")`.
const HUD_PAUSE_MENU: u32 = 0x01c4_6ad2;
/// `joaat("shop_menu")`.
const HUD_SHOP_MENU: u32 = 0x4ce0_2008;

/// Radians per mouse count at sensitivity `1.0` (Darner's default).
const DEFAULT_CAMERA_SENS: f32 = 0.0015;
/// The lowest ratio we accept: anything smaller is a typo, not a preference.
const MIN_CAMERA_SENS: f32 = 0.00005;
/// The highest ratio we accept: above this the camera spins on one count.
const MAX_CAMERA_SENS: f32 = 0.05;
/// The camera counts as live while the title asked for it this recently.
const LIVE_US: u64 = 100_000;
/// A second look camera that asks within this time gets the same motion.
const BLEND_US: u64 = 1_500;
/// Maximum age of the cached wheel/menu hint before a live HUD walk.
const RADIAL_HINT_MAX_AGE_US: u64 = 50_000;

thread_local! {
    /// Calls of `look_pull` under way on this thread: `(real_ret, block)`.
    static LOOK_CALLS: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
}

fn now_us() -> u64 {
    START.elapsed().as_micros() as u64 + 1
}

/// Whether the direct 1:1 mouse camera hook is installed.
pub fn active() -> bool {
    BASE.load(Ordering::Acquire) != 0
}

// ---------------------------------------------------------------------------
// Switches and values (pure, so the unit tests need no title).
// ---------------------------------------------------------------------------

/// `VICTORY_MOUSE_CAMERA=direct`, `native` or `1`.
fn camera_switch(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "direct" | "native" | "1"
    )
}

/// Radians per count at sensitivity `1.0` from `VICTORY_MOUSE_CAMERA_SENS`.
fn camera_sensitivity(raw: Option<&str>) -> f32 {
    raw.and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && (MIN_CAMERA_SENS..=MAX_CAMERA_SENS).contains(v))
        .unwrap_or(DEFAULT_CAMERA_SENS)
}

/// Whether the switch is on *and* the KB+M layer that captures the mouse is
/// on (`VICTORY_KBM_GTA=1`): upstream's `mnk_enabled()` requirement. Without
/// the KB+M layer nothing captures the mouse, so the camera would see no
/// motion at all.
fn wanted() -> bool {
    static WANTED: LazyLock<bool> = LazyLock::new(|| {
        let direct = std::env::var("VICTORY_MOUSE_CAMERA").is_ok_and(|v| camera_switch(&v));
        direct && super::gta_kbm()
    });
    *WANTED
}

/// Radians per count at sensitivity `1.0` (`VICTORY_MOUSE_CAMERA_SENS`).
fn camera_sens() -> f32 {
    static SENS: LazyLock<f32> = LazyLock::new(|| {
        let raw = std::env::var("VICTORY_MOUSE_CAMERA_SENS").ok();
        camera_sensitivity(raw.as_deref())
    });
    *SENS
}

/// Whether the title executable is the build whose offsets these are.
fn build_supported(hash: &str) -> bool {
    hash.eq_ignore_ascii_case(SUPPORTED_BUILD)
}

/// Whether the bytes found at the hook entry are the ones we replace.
fn prologue_matches(found: &[u8]) -> bool {
    found == &LOOK_PULL_PROLOGUE[..]
}

/// Whether a plausible title pointer (in the user half, 4-byte aligned).
fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

// ---------------------------------------------------------------------------
// The delta hand-out rule (pure; the tests drive it with their own clock).
// ---------------------------------------------------------------------------

/// Mouse counts not yet given to the camera.
struct Motion {
    dx: AtomicI32,
    dy: AtomicI32,
}

impl Motion {
    const fn empty() -> Self {
        Self {
            dx: AtomicI32::new(0),
            dy: AtomicI32::new(0),
        }
    }

    fn add(&self, dx: i32, dy: i32) {
        self.dx.fetch_add(dx, Ordering::Relaxed);
        self.dy.fetch_add(dy, Ordering::Relaxed);
    }

    fn take(&self) -> (i32, i32) {
        (
            self.dx.swap(0, Ordering::AcqRel),
            self.dy.swap(0, Ordering::AcqRel),
        )
    }

    fn clear(&self) {
        self.dx.store(0, Ordering::Relaxed);
        self.dy.store(0, Ordering::Relaxed);
    }
}

/// The last hand-out: which block got it, when, and what it got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Latch {
    block: usize,
    at_us: u64,
    dx: i32,
    dy: i32,
}

/// Motion hand-out state, behind [`HANDOUT`]. Pure but for the clock and the
/// [`Motion`] it is given, so the rule is tested without the title.
struct Handout {
    last_us: u64,
    latch: Latch,
}

impl Handout {
    const fn empty() -> Self {
        Self {
            last_us: 0,
            latch: Latch {
                block: 0,
                at_us: 0,
                dx: 0,
                dy: 0,
            },
        }
    }

    /// Records that the title asked for the camera now; returns when it last
    /// did (0: never). Every call counts, blended or not.
    fn touch(&mut self, now_us: u64) -> u64 {
        std::mem::replace(&mut self.last_us, now_us)
    }

    /// The other look camera of the same frame: a call for a *different*
    /// block within [`BLEND_US`] of the last hand-out gets that hand-out
    /// again, and the motion banked for the next first camera stays banked.
    fn blended(&self, now_us: u64, block: usize) -> Option<(i32, i32)> {
        (block != self.latch.block
            && self.latch.block != 0
            && now_us.saturating_sub(self.latch.at_us) < BLEND_US)
            .then_some((self.latch.dx, self.latch.dy))
    }

    /// One camera's hand-out: `motion` is drained, and dropped instead of
    /// delivered when the camera was not asked for within [`LIVE_US`].
    fn take(&mut self, now_us: u64, block: usize, motion: &Motion) -> (i32, i32) {
        let last = self.touch(now_us);
        if let Some(blended) = self.blended(now_us, block) {
            return blended;
        }
        let (dx, dy) = motion.take();
        let taken = if last == 0 || now_us.saturating_sub(last) >= LIVE_US {
            (0, 0)
        } else {
            (dx, dy)
        };
        self.latch = Latch {
            block,
            at_us: now_us,
            dx: taken.0,
            dy: taken.1,
        };
        taken
    }
}

/// The hand-out of one `look_pull` return.
fn take_motion(block: usize) -> (i32, i32) {
    let now = now_us();
    HANDOUT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take(now, block, &CAM)
}

/// Records that the title asked for the camera, without a hand-out (the mouse
/// is not captured: keep the view where it is).
fn remember_look() {
    let now = now_us();
    let mut handout = HANDOUT.lock().unwrap_or_else(|e| e.into_inner());
    handout.touch(now);
}

/// Raw mouse motion (counts) since the last poll. A no-op until the hook is
/// in, so with the switch off the KB+M path costs one atomic load.
pub fn add_motion(dx: i32, dy: i32) {
    if BASE.load(Ordering::Relaxed) != 0 {
        CAM.add(dx, dy);
    }
}

/// Drops motion not yet given to the camera (the mouse was let go, or the
/// camera may not take it now): the view must not jump later.
pub fn clear_motion() {
    CAM.clear();
}

// ---------------------------------------------------------------------------
// HUD gating (fail-safe: anything unreadable keeps the mouse on the stick).
// ---------------------------------------------------------------------------

/// What the title globals say about the wheel and menus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wheel {
    /// No menu and no wheel: the direct camera may run.
    Closed,
    /// The radial wheel, a pause/shop menu or the frontend has the view.
    Open,
    /// Some read failed: same as [`Wheel::Open`], never risk the camera.
    Unknown,
}

/// Whether the direct camera may take the mouse: it is captured, the title
/// asked for the camera recently, and no wheel or menu may be up.
fn live_state(now_us: u64, last_us: u64, captured: bool, wheel: Wheel) -> bool {
    captured && last_us != 0 && now_us.saturating_sub(last_us) < LIVE_US && wheel == Wheel::Closed
}

/// N bytes of our own process at `at`, if the kernel can read them.
fn read<const N: usize>(at: usize) -> Option<[u8; N]> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut out = [0u8; N];
    let mut done = 0usize;
    // SAFETY: the kernel copies at most N bytes into `out`, and fails where
    // there is nothing to read.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            at as *const _,
            out.as_mut_ptr().cast(),
            N,
            &mut done,
        )
    };
    (ok != 0 && done == N).then_some(out)
}

fn read_u8(at: usize) -> Option<u8> {
    read::<1>(at).map(|b| b[0])
}

fn read_u16(at: usize) -> Option<u16> {
    read::<2>(at).map(u16::from_le_bytes)
}

fn read_u32(at: usize) -> Option<u32> {
    read::<4>(at).map(u32::from_le_bytes)
}

fn read_u64(at: usize) -> Option<u64> {
    read::<8>(at).map(u64::from_le_bytes)
}

/// Whether the HUD component `hash` is shown, from the HUD manager's sorted
/// table (`count` entries at `entries`). `None`: a read failed.
fn hud_comp_visible(base: usize, entries: u64, count: usize, hash: u32) -> Option<bool> {
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = entries + (mid * 16) as u64;
        let entry_hash = read_u32(entry as usize)?;
        match entry_hash.cmp(&hash) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                let comp = read_u64((entry + 8) as usize)?;
                if !ptr_ok(comp) {
                    return Some(false);
                }
                let vtbl = read_u64(comp as usize)?;
                if !ptr_ok(vtbl)
                    || read_u64((vtbl + 0x28) as usize)? != (base + HUD_STD_STATE_VFN) as u64
                {
                    return Some(false);
                }
                if read_u8((comp + 0x3a) as usize)? != 2 || read_u16((comp + 0x38) as usize)? != 0 {
                    return Some(false);
                }
                let visible = read_u32((comp + 0x34) as usize)?;
                return Some(visible & 2 != 0 || visible & 1 == 0);
            }
        }
    }
    Some(false)
}

/// The HUD table, when it is there: `(entries, count)`.
fn hud_table(base: usize) -> Option<(u64, usize)> {
    let mgr = read_u64(base + UI_HUD_MGR)?;
    if !ptr_ok(mgr) {
        return None;
    }
    let entries = read_u64((mgr + 0x20) as usize)?;
    let count = read_u16((mgr + 0x28) as usize)? as usize;
    (ptr_ok(entries) && (1..=4096).contains(&count)).then_some((entries, count))
}

/// The wheel/menu state from the title globals. Every unreadable piece makes
/// the answer [`Wheel::Unknown`], which keeps the mouse on the stick.
fn wheel_state(base: usize) -> Wheel {
    let (Some(frontend), Some(user), Some(menu), Some(sys)) = (
        read_u8(base + UI_FRONTEND_ACTIVE),
        read_u8(base + USER_PAUSE),
        read_u8(base + MENU_PAUSE),
        read_u8(base + SYS_PAUSE),
    ) else {
        return Wheel::Unknown;
    };
    if frontend != 0 || user != 0 || menu != 0 || sys != 0 {
        return Wheel::Open;
    }
    let Some(player) = read_u64(base + LOCAL_PLAYER) else {
        return Wheel::Unknown;
    };
    // No player: start screen, load, or a transition. Never the camera.
    if player == 0 {
        return Wheel::Open;
    }
    let Some((entries, count)) = hud_table(base) else {
        return Wheel::Unknown;
    };
    let pause = hud_comp_visible(base, entries, count, HUD_PAUSE_MENU);
    let shop = hud_comp_visible(base, entries, count, HUD_SHOP_MENU);
    let quick = hud_comp_visible(base, entries, count, HUD_QUICK_SELECT);
    if pause == Some(true) || shop == Some(true) || quick == Some(true) {
        Wheel::Open
    } else if pause == Some(false) && shop == Some(false) && quick == Some(false) {
        Wheel::Closed
    } else {
        Wheel::Unknown
    }
}

/// The wheel/menu state now: the poll's cached hint while it is fresh, else a
/// live walk. The camera thread normally sees the 8 ms poll's recent answer.
fn current_wheel() -> Wheel {
    let at = RADIAL_WHEEL_CACHED_US.load(Ordering::Acquire);
    if at != 0 && now_us().saturating_sub(at) <= RADIAL_HINT_MAX_AGE_US {
        if RADIAL_WHEEL_CACHED.load(Ordering::Relaxed) {
            Wheel::Open
        } else {
            Wheel::Closed
        }
    } else {
        wheel_state(BASE.load(Ordering::Acquire))
    }
}

/// Refreshes the cached wheel/menu state from the 8 ms input poll thread.
/// Returns whether the mouse must stay on the stick (wheel/menu up or
/// unknown). With the hook off: no reads, `false`.
pub fn refresh_radial_wheel_cache() -> bool {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return false;
    }
    let blocked = wheel_state(base) != Wheel::Closed;
    RADIAL_WHEEL_CACHED.store(blocked, Ordering::Relaxed);
    RADIAL_WHEEL_CACHED_US.store(now_us(), Ordering::Release);
    blocked
}

/// Whether the mouse turns the camera directly now: the hook is in, the mouse
/// is captured, the title asked for the camera lately, and no wheel or menu
/// may be up. Otherwise the mouse goes to the right stick.
pub fn camera_live() -> bool {
    if BASE.load(Ordering::Relaxed) == 0 {
        return false;
    }
    let last = HANDOUT.lock().unwrap_or_else(|e| e.into_inner()).last_us;
    live_state(
        now_us(),
        last,
        super::CURSOR_LOCKED.load(Ordering::Relaxed),
        current_wheel(),
    )
}

// ---------------------------------------------------------------------------
// The hook itself.
// ---------------------------------------------------------------------------

/// Runs before `look_pull`'s prologue: remembers `(return address, block)`
/// and makes the function return to the after stub instead of its caller.
///
/// # Safety
/// `callhook`'s saved registers and stack return slot.
unsafe extern "C" fn look_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    let block = regs.rcx;
    if !ptr_ok(block) {
        return;
    }
    LOOK_CALLS.with(|c| c.borrow_mut().push((regs.ret, block)));
    regs.ret = AFTER.load(Ordering::Relaxed) as u64;
}

/// Runs after `look_pull` filled the block: adds the mouse motion to the
/// radian deltas and marks the block as moved by a stick.
///
/// # Safety
/// Called by [`callhook`]'s after stub with the function's `rax` and the
/// writable return-address slot.
unsafe extern "C" fn look_returned(_rax: u64, slot: *mut u64) {
    let Some((ret, block)) = LOOK_CALLS.with(|c| c.borrow_mut().pop()) else {
        std::process::abort();
    };
    // SAFETY: the after stub's return-address slot on the stack.
    unsafe { *slot = ret };

    // Fail safe: without the capture the camera must not move, and motion
    // gathered meanwhile must not be delivered when it comes back.
    if !super::CURSOR_LOCKED.load(Ordering::Relaxed) {
        clear_motion();
        remember_look();
        return;
    }
    if current_wheel() != Wheel::Closed {
        clear_motion();
        return;
    }
    let (dx, dy) = take_motion(block as usize);
    if dx == 0 && dy == 0 {
        return;
    }
    // The hook must never unwind into the title's stack.
    let _ = std::panic::catch_unwind(|| add_to_block(block as usize, dx, dy));
}

/// Adds `(dx, dy)` counts to the look block's deltas, scaled by the
/// sensitivity and the title's zoom.
fn add_to_block(block: usize, dx: i32, dy: i32) {
    let base = BASE.load(Ordering::Relaxed);
    let sens = camera_sens() * super::mouse_sens();
    let invert_y = super::mouse_invert_y();
    // SAFETY: `block` is the live `LookInputBlock` whose callee just filled
    // `+0x00..+0x94`; the base is the known build's mapped image.
    unsafe {
        let zoom_x = (block as *const u8)
            .add(0x30)
            .cast::<f32>()
            .read_unaligned();
        let zoom_y = (block as *const u8)
            .add(0x34)
            .cast::<f32>()
            .read_unaligned();
        let sx = if zoom_x.is_finite() && (0.02..=2.0).contains(&zoom_x) {
            zoom_x
        } else {
            1.0
        };
        let sy = if zoom_y.is_finite() && (0.02..=2.0).contains(&zoom_y) {
            zoom_y
        } else {
            1.0
        };
        // Z up, right handed: the mouse right (+dx) turns clockwise
        // (-heading), the mouse up (-dy) raises the pitch.
        let dh = -(dx as f32) * sens * sx;
        let dp = if invert_y { dy as f32 } else { -(dy as f32) } * sens * sy;
        let heading = (block as *mut u8).cast::<f32>();
        let pitch = (block as *mut u8).add(0x04).cast::<f32>();
        let current_h = heading.read_unaligned();
        let current_p = pitch.read_unaligned();
        heading.write_unaligned(if current_h.is_finite() {
            current_h + dh
        } else {
            dh
        });
        pitch.write_unaligned(if current_p.is_finite() {
            current_p + dp
        } else {
            dp
        });
        // The block's "looked lately" fields, as a stick that moved; the
        // title's clock only (0 when unreadable, so the fields stay sane).
        let now_ms = read_u32(base + ENGINE_TIME_MS).unwrap_or(0);
        (block as *mut u8)
            .add(0x8c)
            .cast::<f32>()
            .write_unaligned(1.0);
        (block as *mut u8)
            .add(0x90)
            .cast::<u32>()
            .write_unaligned(now_ms);
        (block as *mut u8).add(0x94).write(1);
    }
}

/// The prologue bytes at the hook entry, from the mapped image of `size`.
fn prologue_at(base: usize, size: usize) -> Option<[u8; LOOK_PULL_PROLOGUE.len()]> {
    if LOOK_PULL.saturating_add(LOOK_PULL_PROLOGUE.len()) > size {
        return None;
    }
    let mut found = [0u8; LOOK_PULL_PROLOGUE.len()];
    // SAFETY: inside the mapped image, whose size the caller gave.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (base + LOOK_PULL) as *const u8,
            found.as_mut_ptr(),
            found.len(),
        );
    }
    Some(found)
}

/// Places the look hook when `VICTORY_MOUSE_CAMERA` asks for it, the KB+M
/// layer is on, and the image is build 1.0.2.1 (hash and prologue match).
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
pub unsafe fn install_if_asked(base: usize, size: usize, hash: &str) {
    if !wanted() {
        return;
    }
    if !build_supported(hash) {
        tracing::warn!(
            build = %hash,
            "mouse camera: the title build is not the one these offsets are for: the mouse stays on the right stick"
        );
        return;
    }
    let Some(found) = prologue_at(base, size) else {
        tracing::warn!("mouse camera: the look function lies outside the image");
        return;
    };
    if !prologue_matches(&found) {
        tracing::warn!(
            ?found,
            "mouse camera: the title's look function differs (another build?): the mouse stays on the right stick"
        );
        return;
    }
    let stub = match callhook::after_stub(look_returned) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "mouse camera: no direct camera (after_stub failed)");
            return;
        }
    };
    AFTER.store(stub, Ordering::Relaxed);
    BASE.store(base, Ordering::Release);
    // SAFETY: the caller's promise; `hook_entry` checks the 8-byte prologue again.
    match unsafe { callhook::hook_entry(base + LOOK_PULL, &LOOK_PULL_PROLOGUE, look_entered) } {
        Ok(()) => tracing::info!(
            at = format_args!("{:#x}", 0x1_4000_0000usize + LOOK_PULL),
            radians_per_count = camera_sens(),
            "mouse camera: direct 1:1 camera hook installed (VICTORY_MOUSE_CAMERA)"
        ),
        Err(e) => {
            BASE.store(0, Ordering::Release);
            tracing::warn!(error = %e, "mouse camera: hook not placed; the mouse stays on the right stick");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_takes_direct_native_and_one() {
        assert!(camera_switch("direct"));
        assert!(camera_switch("native"));
        assert!(camera_switch("1"));
        assert!(camera_switch(" DIRECT "));
        assert!(camera_switch("Native"));
        assert!(!camera_switch("0"));
        assert!(!camera_switch(""));
        assert!(!camera_switch("on"));
        assert!(!camera_switch("true"));
        assert!(!camera_switch("directx"));
    }

    #[test]
    fn the_sensitivity_is_radians_per_count_and_clamped_sane() {
        assert_eq!(camera_sensitivity(None), DEFAULT_CAMERA_SENS);
        assert_eq!(camera_sensitivity(Some("0.002")), 0.002);
        assert_eq!(camera_sensitivity(Some(" 0.001 ")), 0.001);
        assert_eq!(camera_sensitivity(Some("0.00005")), MIN_CAMERA_SENS);
        assert_eq!(camera_sensitivity(Some("0.05")), MAX_CAMERA_SENS);
        // Typos, zero, negatives, out-of-range and non-numbers: the default.
        for bad in ["0", "-1", "1", "1e9", "abc", "", "NaN", "inf", "0.0000001"] {
            assert_eq!(
                camera_sensitivity(Some(bad)),
                DEFAULT_CAMERA_SENS,
                "{bad:?} must fall back to the default"
            );
        }
    }

    #[test]
    fn only_the_builds_look_prologue_is_hooked() {
        assert!(prologue_matches(&LOOK_PULL_PROLOGUE));
        let mut wrong = LOOK_PULL_PROLOGUE;
        wrong[7] = 0x54;
        assert!(
            !prologue_matches(&wrong),
            "one wrong byte must refuse the hook"
        );
        assert!(
            !prologue_matches(&LOOK_PULL_PROLOGUE[..7]),
            "short read refuses"
        );
        assert!(!prologue_matches(&[]));
        assert!(!prologue_matches(&[0u8; 8]));
        assert!(build_supported(SUPPORTED_BUILD));
        assert!(!build_supported(
            "0000000000000000000000000000000000000000000000000000000000000000"
        ));
    }

    #[test]
    fn one_camera_takes_each_motion_once() {
        let mut h = Handout::empty();
        let motion = Motion::empty();
        // The very first call has no earlier one to check liveness against.
        assert_eq!(h.take(1_000, 0x1000, &motion), (0, 0));

        motion.add(4, 5);
        assert_eq!(
            h.take(1_001, 0x1000, &motion),
            (4, 5),
            "one camera per motion"
        );
        // The hand-out drained the counts: the same camera asking again with
        // no new motion gets nothing.
        assert_eq!(h.take(1_002, 0x1000, &motion), (0, 0));
    }

    #[test]
    fn the_second_camera_blends_the_same_motion_within_the_window() {
        let mut h = Handout::empty();
        let motion = Motion::empty();
        h.take(1_000, 0x1000, &motion);
        motion.add(4, 5);
        assert_eq!(h.take(1_001, 0x1000, &motion), (4, 5));
        // Motion banked while the second camera asks is not drained by it.
        motion.add(7, 8);
        assert_eq!(
            h.take(1_001, 0x2000, &motion),
            (4, 5),
            "the second camera of the frame gets the same motion"
        );
        // The first camera's next call gets the banked motion.
        assert_eq!(h.take(1_002, 0x1000, &motion), (7, 8));
    }

    #[test]
    fn a_camera_that_asks_too_late_gets_no_banked_motion() {
        let mut h = Handout::empty();
        let motion = Motion::empty();
        h.take(1_000, 0x1000, &motion);
        motion.add(3, 4);
        // The wheel or a menu was up: the camera was not asked for LIVE_US.
        assert_eq!(h.take(1_000 + LIVE_US, 0x1000, &motion), (0, 0));
        assert_eq!(motion.take(), (0, 0), "stale motion is dropped, not banked");
        // Once more recently asked, motion is delivered again.
        motion.add(1, 2);
        assert_eq!(h.take(2_000 + LIVE_US, 0x1000, &motion), (1, 2));
    }

    #[test]
    fn a_second_camera_after_the_blend_window_gets_new_motion_instead() {
        let mut h = Handout::empty();
        let motion = Motion::empty();
        h.take(1_000, 0x1000, &motion);
        motion.add(5, 6);
        assert_eq!(h.take(1_001, 0x1000, &motion), (5, 6));
        motion.add(9, 9);
        // Same frame but past BLEND_US: a fresh hand-out, not the latch.
        assert_eq!(h.take(1_001 + BLEND_US, 0x2000, &motion), (9, 9));
    }

    #[test]
    fn the_wheel_or_a_menu_keeps_the_mouse_on_the_stick() {
        // Live only when captured, recently asked for, and nothing is up.
        assert!(live_state(1_000, 900, true, Wheel::Closed));
        assert!(!live_state(1_000, 900, true, Wheel::Open));
        assert!(
            !live_state(1_000, 900, true, Wheel::Unknown),
            "an unreadable HUD must never move the camera"
        );
        assert!(
            !live_state(1_000, 900, false, Wheel::Closed),
            "not captured"
        );
        assert!(!live_state(1_000, 0, true, Wheel::Closed), "never asked");
        assert!(
            !live_state(900 + LIVE_US, 900, true, Wheel::Closed),
            "asked too long ago (a menu, the map)"
        );
        assert!(live_state(899 + LIVE_US, 900, true, Wheel::Closed));
    }
}
