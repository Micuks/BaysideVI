//! Two opt-in vehicle controls for the keyboard and mouse, title build
//! 1.0.2.1 only (image offsets; the build's BLAKE3 hash and the five bytes of
//! the one call hooked are checked). Both are off by default: the title then
//! behaves exactly as without them, and nothing of it is read.
//!
//! - Keyboard driving (`VICTORY_KEYBOARD_DRIVING=1`): in the driver's seat of
//!   a car, boat or bike (not an aircraft), the move up / down keys (W / S)
//!   become the right / left triggers (gas / brake), Shift / Ctrl the left
//!   stick's up / down (lean), and the mouse's left / right buttons the
//!   right / left shoulders. `seated` applies it to the stand-in pad,
//!   [`seat`] reads where the player sits from the title's entity / component
//!   state.
//! - No vehicle camera auto-center (`VICTORY_VEHICLE_AUTO_CENTER=0`): the
//!   call at `image + 0x007c_5ee1` to the follow camera's auto-center update
//!   (`+0x00b6_9900`) is redirected through a stub of ours. While the player
//!   sits in a vehicle, the heading and pitch the update follows are kept and
//!   its springs left at rest, so the camera stays where the player left it.
//!
//! Ported from gamingwithhomie/larp vehicle.rs (GPL-3.0-or-later), from
//! Darner (TrustNo1).
//!
//! Why a stub of our own rather than the loader's `callhook` entry hook: that
//! hook replaces a function's *first* bytes and takes that function's return,
//! which fits the update's entry, not this one call. The update is called
//! from elsewhere too, and the bytes of its entry are not the ones this port
//! knows. So the five bytes at the call site (checked to be `call update`)
//! become `call stub`; the stub saves the volatile registers and xmm0-5, runs
//! `ac_entered` with them, restores them, points the update's return at the
//! loader's after stub and jumps to the update. The after stub lands in
//! `ac_returned`, which puts the heading / pitch back and returns to the
//! instruction after the call, exactly as the call would have.
//!
//! `VICTORY_VEHICLE_AUTO_CENTER=auto` is the GTA V PC feel: after mouse
//! motion the camera is held where the player left it for 1.5 s, then the
//! title's own auto-center brings it back behind the vehicle (its springs are
//! left at rest at the held heading, so the return is smooth). The KB+M
//! layer's capture is what knows when the mouse last moved: `mouse_pad` calls
//! [`note_mouse_motion`], one function call beside the pad call it already
//! makes.

#[cfg(windows)]
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::modules::gameinput::{A, KeyState, LEFT_SHOULDER, LEFT_STICK, PadState, RIGHT_SHOULDER};

/// BLAKE3 of build 1.0.2.1's original executable: the same value the adjacent
/// hooks and `run.rs`'s `SUPPORTED` accept.
#[cfg(windows)]
const SUPPORTED_BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

// Title globals, image offsets from the preferred base `0x1_4000_0000`.
const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const LOCAL_PLAYER: usize = 0x0ab5_6e38;

/// The follow camera's call to its auto-center update
/// (`0x1407c5ee1: call 0x140b69900`), and the update itself.
#[cfg(any(windows, test))]
const AUTO_CENTER_CALL_SITE: usize = 0x007c_5ee1;
#[cfg(any(windows, test))]
const AUTO_CENTER_UPDATE: usize = 0x00b6_9900;

const ENTITY_TYPE_VEHICLE: u8 = 2;
const ENTITY_TYPE_PED: u8 = 3;
const INVALID_HANDLE_IDX: u32 = 0x0001_ffff;
/// The vehicle's model info (`[veh + 0x20]`): `(u8 [+0x99] & 7) == 5` is a
/// vehicle's; `u32 [+0x1dc]` its type (1 plane, 5 helicopter, 6 blimp).
const MODEL_TYPE_MASK: u8 = 0x07;
const MODEL_TYPE_VEHICLE: u8 = 5;
const VEH_MODEL_TYPE_OFF: u64 = 0x1dc;
const VEH_TYPE_AIRCRAFT_MASK: u32 = 0x62;
/// The peds' component table: stride (u32), map (*u16), pools.
const PED_COMP_STRIDE: usize = 0x0abb_eecc;
const PED_COMP_MAP: usize = 0x0abb_eed8;
const PED_COMP_POOLS: usize = 0x0abb_eee8;
const PED_COMP_VEH_ALT: usize = 0x46;
const PED_COMP_VEHICLE: usize = 0x47;
const PED_IN_VEHICLE_BIT: u32 = 0x20;
/// The ped pool, and the entity pools' ped entry.
const PED_POOL: usize = 0x0abb_6918;
const ENTITY_POOL_PED: usize = 0x0abb_e7d8;
/// The per-entity-type component registry; `+0x77` the seat component's slot.
const GLOBAL_COMP_REGISTRY: usize = 0x0abb_f3b0;
const GLOBAL_COMP_REG_STRIDE: usize = 0x238;
const VEH_SEAT_COMP_SLOT_OFF: usize = 0x77;

/// The image, once it is known to be build 1.0.2.1 and a feature is on
/// (0: nothing installed, and nothing of the title is read).
static BASE: AtomicUsize = AtomicUsize::new(0);
/// `VICTORY_KEYBOARD_DRIVING=1` and the build is the one the offsets are for.
static KEYBOARD_DRIVING: AtomicBool = AtomicBool::new(false);
/// What `VICTORY_VEHICLE_AUTO_CENTER` asks of the title's auto-center:
/// `Off` (unset or `1`: the title's own), `Always` (`0`: held free), or `Auto`
/// (free for [`AUTO_CENTER_IDLE`] after mouse motion, then the title centers
/// again).
#[cfg(windows)]
static AUTO_CENTER: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
/// When the mouse last moved, µs since [`START`] (0: never).
static LAST_MOTION_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
/// How long `auto` keeps the camera free after the last mouse motion
/// (upstream's `AUTO_CENTER_IDLE_DELAY_US`).
const AUTO_CENTER_IDLE: std::time::Duration = std::time::Duration::from_millis(1_500);

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

fn ptr_ok_u16(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 1) == 0
}

// ---------------------------------------------------------------------------
// Switches (pure, so the unit tests need no title).
// ---------------------------------------------------------------------------

/// Whether a boolean switch value is on: `1`, `true`, `yes` or `on`, in any
/// case and with surrounding whitespace, the spellings `gameinput`'s flags
/// take. Nothing set, or anything else: off.
fn switch_on(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// What `VICTORY_VEHICLE_AUTO_CENTER` asks of the title's auto-center.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoCenter {
    /// Unset or `1`: the title's own auto-center, as before.
    Off,
    /// `0`: the camera is held where the player left it, in every vehicle seat.
    Always,
    /// `auto`: held after mouse motion, then the title centers again.
    Auto,
}

impl AutoCenter {
    /// Whether the auto-center update is bypassed now, given how long ago the
    /// mouse last moved (`None`: never, or the KB+M layer is off).
    fn bypass(self, since_motion: Option<std::time::Duration>) -> bool {
        match self {
            Self::Off => false,
            Self::Always => true,
            Self::Auto => since_motion.is_some_and(|age| age < AUTO_CENTER_IDLE),
        }
    }
}

/// [`AutoCenter`] from the switch's text: `0`/`false`/`no`/`off` hold the
/// camera free always, `auto` after mouse motion, anything else (unset, `1`,
/// `true`, `yes`, `on`) the title's own. Pure, so the tests need no title.
fn auto_center_mode(value: Option<&str>) -> AutoCenter {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "false" | "no" | "off") => AutoCenter::Always,
        Some("auto") => AutoCenter::Auto,
        _ => AutoCenter::Off,
    }
}

/// Whether the title executable is the build whose offsets these are.
#[cfg(windows)]
fn build_supported(hash: &str) -> bool {
    hash.eq_ignore_ascii_case(SUPPORTED_BUILD)
}

/// Keyboard driving is on, the build matched, and a driver's seat is read.
pub fn keyboard_driving() -> bool {
    KEYBOARD_DRIVING.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Where the player sits (pure decision over the raw fields; `seat` reads them).
// ---------------------------------------------------------------------------

/// Where the local player sits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Seat {
    /// On foot, out of play, or no player.
    #[default]
    None,
    /// The driver's seat of a car, boat or bike.
    Driver,
    /// The pilot's seat of an aircraft (keyboard driving leaves it alone).
    AircraftPilot,
    /// A vehicle, but not the driver's seat.
    Passenger,
}

/// The raw fields the seat decision is made from, read by [`seat`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SeatFacts {
    /// A local player exists and is a ped.
    ped: bool,
    /// The ped's vehicle component names a vehicle entity.
    in_vehicle: bool,
    /// The driver seat of that vehicle holds the local player.
    driver: bool,
    /// The vehicle's model type is an aircraft (plane, helicopter, blimp).
    aircraft: bool,
}

/// The seat those fields describe. Pure: the tests feed it the fields.
fn seat_from(facts: SeatFacts) -> Seat {
    if !facts.ped || !facts.in_vehicle {
        return Seat::None;
    }
    if !facts.driver {
        return Seat::Passenger;
    }
    if facts.aircraft {
        return Seat::AircraftPilot;
    }
    Seat::Driver
}

/// The title is in play: no front end, pause or map, and a local player.
///
/// The larp original also asks its map layer whether the map is open; this
/// tree has no map-state reader, and the pause globals cover the menus.
fn in_play(base: usize) -> bool {
    // SAFETY: `.data` globals of the 1.0.2.1 image, checked against its hash
    // before `BASE` was set.
    unsafe {
        *((base + UI_FRONTEND_ACTIVE) as *const u8) == 0
            && *((base + USER_PAUSE) as *const u8) == 0
            && *((base + MENU_PAUSE) as *const u8) == 0
            && *((base + SYS_PAUSE) as *const u8) == 0
            && ((base + LOCAL_PLAYER) as *const u64).read_unaligned() != 0
    }
}

/// # Safety
/// `map` and `pools` may be any values; every pointer is checked.
unsafe fn ecs_slot_ptr(
    ent_idx: usize,
    stride: usize,
    map: u64,
    pools: u64,
    comp_id: usize,
) -> Option<u64> {
    if ent_idx == INVALID_HANDLE_IDX as usize
        || !(1..=512).contains(&stride)
        || comp_id >= stride
        || !ptr_ok_u16(map)
        || !ptr_ok(pools)
    {
        return None;
    }
    // SAFETY: pointer-shaped tables, the component below the stride.
    unsafe {
        let slot = (map as *const u16)
            .add(ent_idx * stride + comp_id)
            .read_unaligned();
        if slot == 0xffff {
            return None;
        }
        let pool_base = ((pools + (comp_id * 16) as u64) as *const u64).read_unaligned();
        let elem_size = ((pools + (comp_id * 16 + 8) as u64) as *const u64).read_unaligned();
        if !ptr_ok(pool_base) || !(1..=0x4_0000).contains(&elem_size) {
            return None;
        }
        let comp = pool_base.checked_add(u64::from(slot).checked_mul(elem_size)?)?;
        ptr_ok(comp).then_some(comp)
    }
}

/// # Safety
/// `base` is the mapped 1.0.2.1 image.
unsafe fn ped_comp(base: usize, ped_handle: u32, comp_id: usize) -> Option<u64> {
    // The handle's type bits of a ped entity.
    if (ped_handle & 0x003e_0000) != 0x0006_0000 {
        return None;
    }
    // SAFETY: `.data` globals of the image.
    unsafe {
        let stride = ((base + PED_COMP_STRIDE) as *const u32).read_unaligned() as usize;
        let map = ((base + PED_COMP_MAP) as *const u64).read_unaligned();
        let pools = ((base + PED_COMP_POOLS) as *const u64).read_unaligned();
        ecs_slot_ptr(
            (ped_handle & INVALID_HANDLE_IDX) as usize,
            stride,
            map,
            pools,
            comp_id,
        )
    }
}

/// # Safety
/// `base` is the mapped 1.0.2.1 image.
unsafe fn ped_from_pool_ref(base: usize, ped_ref: u32) -> Option<u64> {
    let idx = ped_ref & INVALID_HANDLE_IDX;
    if idx == INVALID_HANDLE_IDX {
        return None;
    }
    // SAFETY: the ped pool (a `.data` global), its fields pointer-checked.
    unsafe {
        let mut pool = ((base + PED_POOL) as *const u64).read_unaligned();
        if !ptr_ok(pool) {
            pool = ((base + ENTITY_POOL_PED) as *const u64).read_unaligned();
        }
        if !ptr_ok(pool) {
            return None;
        }
        let storage = (pool as *const u64).read_unaligned();
        let elem_size = u64::from(((pool + 0x08) as *const u32).read_unaligned());
        let flags_ptr = ((pool + 0x28) as *const u64).read_unaligned();
        let occ_mask = ((pool + 0x30) as *const u32).read_unaligned();
        if !ptr_ok(storage)
            || !ptr_ok(flags_ptr)
            || occ_mask == 0
            || !(1..=0x4_0000).contains(&elem_size)
        {
            return None;
        }
        let flag = ((flags_ptr + u64::from(idx) * 4) as *const u32).read_unaligned();
        if (flag & occ_mask) != occ_mask || (flag & 0x07fe_0000) != (ped_ref & 0xfffe_0000) {
            return None;
        }
        let ped = storage.checked_add(u64::from(idx).checked_mul(elem_size)?)?;
        (ptr_ok(ped) && ((ped + 0x30) as *const u8).read() == ENTITY_TYPE_PED).then_some(ped)
    }
}

/// # Safety
/// `base` is the mapped 1.0.2.1 image; `player` a checked pointer.
unsafe fn vehicle_ped_is_in(base: usize, player: u64, ped_handle: u32) -> Option<u64> {
    // SAFETY: the player checked a ped, then its vehicle components.
    unsafe {
        if ((player + 0x30) as *const u8).read() != ENTITY_TYPE_PED {
            return None;
        }
        if let Some(comp) = ped_comp(base, ped_handle, PED_COMP_VEHICLE) {
            let flags = ((comp + 0x10) as *const u32).read_unaligned();
            let veh = ((comp + 0x898) as *const u64).read_unaligned();
            if flags & PED_IN_VEHICLE_BIT != 0
                && ptr_ok(veh)
                && ((veh + 0x30) as *const u8).read() == ENTITY_TYPE_VEHICLE
            {
                return Some(veh);
            }
        }
        if let Some(comp) = ped_comp(base, ped_handle, PED_COMP_VEH_ALT)
            && ((comp + 0xdb2) as *const u8).read() & 1 != 0
        {
            let veh = ((comp + 0xda0) as *const u64).read_unaligned();
            if ptr_ok(veh) && ((veh + 0x30) as *const u8).read() == ENTITY_TYPE_VEHICLE {
                return Some(veh);
            }
        }
        None
    }
}

/// # Safety
/// `base` is the mapped 1.0.2.1 image.
unsafe fn veh_seat_comp(base: usize, veh_handle: u32) -> Option<u64> {
    // The handle's type bits of a vehicle entity.
    if (veh_handle & 0x003e_0000) != 0x0004_0000 {
        return None;
    }
    let ent_idx = (veh_handle & INVALID_HANDLE_IDX) as usize;
    let type_idx = ((veh_handle >> 17) & 0x1f) as usize;
    // SAFETY: the registry, in the image's `.data` (32 entries).
    unsafe {
        let reg = base + GLOBAL_COMP_REGISTRY + type_idx * GLOBAL_COMP_REG_STRIDE;
        let stride = ((reg + 0x14) as *const u32).read_unaligned() as usize;
        let comp_slot = ((reg + VEH_SEAT_COMP_SLOT_OFF) as *const u8).read() as usize;
        if comp_slot == 0xff {
            return None;
        }
        let map = ((reg + 0x20) as *const u64).read_unaligned();
        let pools = ((reg + 0x30) as *const u64).read_unaligned();
        ecs_slot_ptr(ent_idx, stride, map, pools, comp_slot)
    }
}

/// # Safety
/// `base` is the mapped 1.0.2.1 image; `veh` a checked vehicle.
unsafe fn is_driver_of(base: usize, veh: u64, player: u64) -> bool {
    // SAFETY: the vehicle's seat manager (`seat_comp + 0x40`) and its driver's
    // ped, each pointer-checked.
    unsafe {
        let veh_handle = ((veh + 0x9c) as *const u32).read_unaligned();
        let Some(seat_comp) = veh_seat_comp(base, veh_handle) else {
            return false;
        };
        let seat_mgr = seat_comp + 0x40;
        let driver_seat = (seat_mgr as *const u8).read() as usize;
        if driver_seat > 0x0f {
            return false;
        }
        let ped_ref = ((seat_mgr + 0x44 + (driver_seat * 4) as u64) as *const u32).read_unaligned();
        ped_from_pool_ref(base, ped_ref) == Some(player)
    }
}

/// # Safety
/// `veh` may be any value; its pointers are checked.
unsafe fn is_aircraft(veh: u64) -> bool {
    let veh = veh & !0x0f;
    if !ptr_ok(veh) {
        return false;
    }
    // SAFETY: the vehicle's model info, pointer-checked.
    unsafe {
        let model_info = ((veh + 0x20) as *const u64).read_unaligned();
        if !ptr_ok(model_info)
            || ((model_info + 0x99) as *const u8).read() & MODEL_TYPE_MASK != MODEL_TYPE_VEHICLE
        {
            return false;
        }
        let veh_type = ((model_info + VEH_MODEL_TYPE_OFF) as *const u32).read_unaligned();
        veh_type <= 6 && (VEH_TYPE_AIRCRAFT_MASK >> veh_type) & 1 != 0
    }
}

/// The raw seat fields of the local player, read from the title.
///
/// # Safety
/// `base` is the mapped, build-checked 1.0.2.1 image; every pointer read
/// through is range- and alignment-checked first.
unsafe fn seat_facts(base: usize) -> SeatFacts {
    // SAFETY: the local player global, then its entity state.
    unsafe {
        let player = ((base + LOCAL_PLAYER) as *const u64).read_unaligned();
        if !ptr_ok(player) || ((player + 0x30) as *const u8).read() != ENTITY_TYPE_PED {
            return SeatFacts::default();
        }
        let handle = ((player + 0x9c) as *const u32).read_unaligned();
        let Some(veh) = vehicle_ped_is_in(base, player, handle) else {
            return SeatFacts {
                ped: true,
                ..SeatFacts::default()
            };
        };
        SeatFacts {
            ped: true,
            in_vehicle: true,
            driver: is_driver_of(base, veh, player),
            aircraft: is_aircraft(veh),
        }
    }
}

/// Where the local player sits: [`Seat::None`] on foot, out of play, or when
/// neither feature is on (nothing of the title is read then).
pub fn seat() -> Seat {
    static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    let base = BASE.load(Ordering::Acquire);
    let seat = if base == 0 || !in_play(base) {
        Seat::None
    } else {
        // SAFETY: `BASE` is set only for build 1.0.2.1, in play.
        seat_from(unsafe { seat_facts(base) })
    };
    let code = seat as u8;
    if LAST.swap(code, Ordering::Relaxed) != code {
        tracing::debug!(?seat, "vehicle controls: seat changed");
    }
    seat
}

// ---------------------------------------------------------------------------
// Keyboard driving: the stand-in pad at the wheel.
// ---------------------------------------------------------------------------

/// The stand-in pad while the player drives, else `pad` unchanged.
///
/// In the driver's seat of a car, boat or bike: W / S are the right / left
/// triggers (gas / brake, added to whatever the pad has), Shift / Ctrl the
/// left stick's up / down (lean, replacing W / S there), and the mouse's left
/// / right buttons the right / left shoulders instead of the triggers. The
/// keys' on-foot bindings (Shift sprints, Ctrl crouches) yield while they
/// lean. With `VICTORY_KEYBOARD_DRIVING` unset this is one atomic load, and
/// no title memory is read.
pub(crate) fn seated(pad: PadState, keys: &[KeyState], mouse: PadState) -> PadState {
    if !keyboard_driving() || seat() != Seat::Driver {
        return pad;
    }
    let held = |vk: u8| keys.iter().any(|k| k.virtual_key == vk);
    // Shift and Ctrl are reported as their left / right keys (`0xA0..=0xA3`);
    // the GTA bindings use those, not the generic `0x10..=0x12`.
    let shift = held(0xA0) || held(0xA1);
    let ctrl = held(0xA2) || held(0xA3);
    let mut pad = pad;
    if shift {
        pad.buttons &= !A; // sprint yields to lean
    }
    if ctrl {
        pad.buttons &= !LEFT_STICK; // crouch / horn yields to lean
    }
    pad.left_y = f32::from(shift as u8) - f32::from(ctrl as u8);
    let gas = held(b'W');
    let brake = held(b'S');
    // The mouse pad's triggers are LMB (RT) and RMB (LT): at the wheel they
    // are the shoulders, so they do not stay on the triggers.
    let lmb = mouse.right_trigger > 0.5;
    let rmb = mouse.left_trigger > 0.5;
    pad.right_trigger = if lmb {
        f32::from(gas as u8)
    } else {
        pad.right_trigger.max(f32::from(gas as u8))
    };
    pad.left_trigger = if rmb {
        f32::from(brake as u8)
    } else {
        pad.left_trigger.max(f32::from(brake as u8))
    };
    if lmb {
        pad.buttons |= RIGHT_SHOULDER;
    }
    if rmb {
        pad.buttons |= LEFT_SHOULDER;
    }
    pad
}

// ---------------------------------------------------------------------------
// The auto-center call hook.
// ---------------------------------------------------------------------------

/// The five bytes of `call target` at `site`, if the displacement fits.
#[cfg(any(windows, test))]
fn call_to(site: usize, target: usize) -> Option<[u8; 5]> {
    let rel = i32::try_from(target as i64 - (site as i64 + 5)).ok()?;
    let [a, b, c, d] = rel.to_le_bytes();
    Some([0xe8, a, b, c, d])
}

/// Whether `found` are the five bytes of `call target` at `site`.
#[cfg(any(windows, test))]
fn is_call_to(found: &[u8], site: usize, target: usize) -> bool {
    call_to(site, target).is_some_and(|call| found == call)
}

#[cfg(windows)]
thread_local! {
    /// Auto-center calls under way on this thread:
    /// `(real return address, (auto center, heading, pitch) to hold)`.
    static AC_CALLS: RefCell<Vec<(u64, Option<(u64, f32, f32)>)>> = const { RefCell::new(Vec::new()) };
}

/// Records that the mouse moved now, for `VICTORY_VEHICLE_AUTO_CENTER=auto`:
/// the KB+M layer's capture calls this beside the pad it builds. One atomic
/// store; harmless when no hook is installed.
pub fn note_mouse_motion() {
    let start = *START.get_or_init(std::time::Instant::now);
    let us = start.elapsed().as_micros().min(u64::MAX as u128) as u64;
    LAST_MOTION_US.store(us, Ordering::Relaxed);
}

/// How long ago the mouse last moved, `None` when it never did.
fn since_last_motion() -> Option<std::time::Duration> {
    let last = LAST_MOTION_US.load(Ordering::Relaxed);
    if last == 0 {
        return None;
    }
    let start = *START.get_or_init(std::time::Instant::now);
    start.elapsed().checked_sub(std::time::Duration::from_micros(last))
}

#[cfg(windows)]
fn should_bypass_auto_center() -> bool {
    let mode = match AUTO_CENTER.load(Ordering::Relaxed) {
        1 => AutoCenter::Always,
        2 => AutoCenter::Auto,
        _ => AutoCenter::Off,
    };
    mode.bypass(since_last_motion())
}

/// The heading / pitch the auto-center at `ac` follows, when its update is to
/// be bypassed (flag 0, in a vehicle).
#[cfg(windows)]
fn auto_center_state(ac: u64, flag: u64) -> Option<(u64, f32, f32)> {
    if !should_bypass_auto_center() || (flag & 0xff) != 0 || !ptr_ok(ac) || seat() == Seat::None {
        return None;
    }
    // SAFETY: `ac + 0xd8` / `ac + 0xe0` hold pointers to the current heading
    // and pitch (the auto-center's layout in 1.0.2.1), each checked.
    let (h, p) = unsafe {
        let h_ptr = ((ac + 0xd8) as *const u64).read_unaligned();
        let p_ptr = ((ac + 0xe0) as *const u64).read_unaligned();
        if !ptr_ok(h_ptr) || !ptr_ok(p_ptr) {
            return None;
        }
        (
            (h_ptr as *const f32).read_unaligned(),
            (p_ptr as *const f32).read_unaligned(),
        )
    };
    (h.is_finite() && p.is_finite()).then_some((ac, h, p))
}

/// A damped spring (0x1c bytes) at rest at `val`.
///
/// # Safety
/// `spring` points into the live auto-center.
#[cfg(any(windows, test))]
unsafe fn reset_spring(spring: *mut u8, val: f32) {
    // SAFETY: the caller's.
    unsafe {
        spring.cast::<f32>().write_unaligned(val);
        spring.add(0x04).cast::<f32>().write_unaligned(0.0);
        spring.add(0x10).cast::<f32>().write_unaligned(val);
        spring.add(0x18).cast::<f32>().write_unaligned(1.0);
    }
}

/// The auto-center's outputs held at `(h, p)`, its springs at rest.
///
/// # Safety
/// `ac` is the live auto-center whose update just returned.
#[cfg(any(windows, test))]
unsafe fn hold(ac: u64, h: f32, p: f32) {
    let out = [h, p, 0.0f32, 0.0f32];
    // SAFETY: the caller's; the output pointer is checked before use.
    unsafe {
        let out_ptr = ((ac + 0xe8) as *const u64).read_unaligned();
        if ptr_ok(out_ptr) {
            (out_ptr as *mut [f32; 4]).write_unaligned(out);
        }
        let a = ac as *mut u8;
        a.add(0xf0).cast::<[f32; 4]>().write_unaligned(out);
        reset_spring(a.add(0x48), 0.0);
        reset_spring(a.add(0x64), 0.0);
        reset_spring(a.add(0x80), h);
        reset_spring(a.add(0x9c), p);
        a.add(0x178).cast::<f32>().write_unaligned(0.0);
    }
}

/// Runs before the auto-center update `(rcx = auto center, dl = flag)`:
/// records the heading / pitch to hold and the call's real return address.
/// The stub always sends the update's return to the after stub, so this runs
/// for every call and the after stub decides what to do.
///
/// # Safety
/// `callhook`'s saved volatile registers and stack return slot.
#[cfg(windows)]
unsafe extern "C" fn ac_entered(regs: *mut victory_loader::callhook::Regs) {
    // SAFETY: `callhook`'s saved registers.
    let regs = unsafe { &mut *regs };
    let (ret, ac, flag) = (regs.ret, regs.rcx, regs.rdx);
    let state = std::panic::catch_unwind(|| auto_center_state(ac, flag))
        .ok()
        .flatten();
    AC_CALLS.with(|c| c.borrow_mut().push((ret, state)));
}

/// Runs after the auto-center update: puts the heading / pitch back and the
/// springs at rest, then returns to the instruction after the call.
///
/// # Safety
/// Called by `callhook`'s after stub with the update's `rax` and the writable
/// return-address slot.
#[cfg(windows)]
unsafe extern "C" fn ac_returned(_rax: u64, slot: *mut u64) {
    let Some((ret, state)) = AC_CALLS.with(|c| c.borrow_mut().pop()) else {
        std::process::abort();
    };
    // SAFETY: the after stub's return-address slot on the stack.
    unsafe { *slot = ret };
    if let Some((ac, h, p)) = state {
        // The hook must never unwind into the title's stack.
        let _ = std::panic::catch_unwind(|| {
            // SAFETY: `ac` was checked in `auto_center_state` for this call.
            unsafe { hold(ac, h, p) }
        });
    }
}

/// The stub the call site is redirected to: save flags, the volatile general
/// registers and xmm0-5, call `before` with the saved registers, restore
/// everything, point the call's return at `after` and jump to `target`.
///
/// Stack: the call to this stub pushed the return address, so `rsp` is
/// `8 mod 16` on entry, as at the original call. Eight 8-byte pushes and
/// `sub rsp, 0x88` (which leaves the Win64 shadow space at `rsp`) make `rsp`
/// 16-byte aligned before the call to `before`, and the eight pushes plus the
/// `0x88` bytes are undone before `jmp target`, so the update sees the same
/// `rsp`, arguments, flags and xmm registers as without the redirect.
#[cfg(windows)]
fn redirect_stub(before: usize, after: usize, target: usize) -> Vec<u8> {
    let mut c = vec![0x9c]; // pushfq
    c.extend([0x50, 0x51, 0x52]); // push rax, rcx, rdx
    c.extend([0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53]); // push r8..r11
    c.extend([0x48, 0x81, 0xec, 0x88, 0, 0, 0]); // sub rsp, 0x88
    for x in 0..6u8 {
        // movdqu [rsp + 0x20 + 0x10 * x], xmmN
        c.extend([0xf3, 0x0f, 0x7f, 0x44 | x << 3, 0x24, 0x20 + 0x10 * x]);
    }
    c.extend([0x48, 0x8d, 0x8c, 0x24, 0x88, 0, 0, 0]); // lea rcx, [rsp + 0x88]
    c.extend([0x48, 0xb8]); // mov rax, before
    c.extend((before as u64).to_le_bytes());
    c.extend([0xff, 0xd0]); // call rax
    for x in 0..6u8 {
        // movdqu xmmN, [rsp + 0x20 + 0x10 * x]
        c.extend([0xf3, 0x0f, 0x6f, 0x44 | x << 3, 0x24, 0x20 + 0x10 * x]);
    }
    c.extend([0x48, 0x81, 0xc4, 0x88, 0, 0, 0]); // add rsp, 0x88
    c.extend([0x41, 0x5b, 0x41, 0x5a, 0x41, 0x59, 0x41, 0x58]); // pop r11..r8
    c.extend([0x5a, 0x59, 0x58, 0x9d]); // pop rdx, rcx, rax, popfq
    c.extend([0x48, 0xb8]); // mov rax, after
    c.extend((after as u64).to_le_bytes());
    c.extend([0x48, 0x89, 0x04, 0x24]); // mov [rsp], rax
    c.extend([0xff, 0x25, 0, 0, 0, 0]); // jmp qword ptr [rip]
    c.extend((target as u64).to_le_bytes());
    c
}

/// Places the auto-center redirect: the call site's bytes are checked first,
/// so another build is left alone and its auto-center stays.
///
/// The stub's page comes from the loader's public `console_insn::near` (the
/// only public allocator for code within `rel32` reach of the title;
/// `victory_loader::tls::near` is crate-private).
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
#[cfg(windows)]
unsafe fn install_auto_center(base: usize, size: usize) -> bool {
    let site = base + AUTO_CENTER_CALL_SITE;
    let target = base + AUTO_CENTER_UPDATE;
    if AUTO_CENTER_CALL_SITE + 5 > size {
        tracing::warn!("vehicle camera: the auto-center call lies outside the image");
        return false;
    }
    // SAFETY: inside the mapped image (checked above); nothing runs yet.
    let found = unsafe { std::slice::from_raw_parts(site as *const u8, 5) };
    if !is_call_to(found, site, target) {
        tracing::warn!(
            found = ?found,
            "vehicle camera: the auto-center call is not the expected one (another build?); the title's auto-center stays"
        );
        return false;
    }
    let after = match victory_loader::callhook::after_stub(ac_returned) {
        Ok(after) => after,
        Err(e) => {
            tracing::warn!(error = %e, "vehicle camera: no after stub, the title's auto-center stays");
            return false;
        }
    };
    let Some(page) = victory_loader::console_insn::near(site) else {
        tracing::warn!("vehicle camera: no room for code near the auto-center call");
        return false;
    };
    let code = redirect_stub(ac_entered as *const () as usize, after, target);
    let Some(call) = call_to(site, page) else {
        tracing::warn!("vehicle camera: the stub is out of reach of the call");
        return false;
    };
    // SAFETY: our own fresh page (writable), then the call's five bytes, which
    // were just compared; nothing runs yet.
    unsafe {
        if let Err(why) = victory_loader::constant_ring::write_code(page, &code) {
            tracing::warn!(why, "vehicle camera: the stub could not be written");
            return false;
        }
        if let Err(why) = victory_loader::constant_ring::write_code(site, &call) {
            tracing::warn!(why, "vehicle camera: the call could not be redirected");
            return false;
        }
    }
    tracing::info!(
        at = format_args!("{AUTO_CENTER_CALL_SITE:#x}"),
        "vehicle camera: the follow camera's auto-center is held off in vehicles (VICTORY_VEHICLE_AUTO_CENTER=0)"
    );
    true
}

/// Turns on what the environment asks for, if the image is build 1.0.2.1.
/// Neither switch set: nothing is installed and nothing of the title is read.
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
#[cfg(windows)]
pub unsafe fn install_if_asked(base: usize, size: usize, hash: &str) {
    let driving = switch_on(std::env::var("VICTORY_KEYBOARD_DRIVING").ok().as_deref());
    let mode = auto_center_mode(std::env::var("VICTORY_VEHICLE_AUTO_CENTER").ok().as_deref());
    let held_off = mode != AutoCenter::Off;
    if !driving && !held_off {
        return;
    }
    if !build_supported(hash) {
        tracing::warn!(
            build = %hash,
            "vehicle controls: not for this build, keyboard driving and the auto-center switch stay off"
        );
        return;
    }
    BASE.store(base, Ordering::Release);
    if driving {
        KEYBOARD_DRIVING.store(true, Ordering::Relaxed);
        tracing::info!(
            "vehicle controls: keyboard driving on (W / S are gas / brake at the wheel)"
        );
    }
    if held_off {
        AUTO_CENTER.store(
            match mode {
                AutoCenter::Always => 1,
                AutoCenter::Auto => 2,
                AutoCenter::Off => 0,
            },
            Ordering::Release,
        );
        // SAFETY: the caller's promise.
        let hooked = unsafe { install_auto_center(base, size) };
        if hooked {
            tracing::info!(
                mode = ?mode,
                "vehicle controls: the camera is held where it is left{}",
                if mode == AutoCenter::Auto {
                    " for 1.5 s after mouse motion"
                } else {
                    " while in a vehicle"
                }
            );
        }
        if !hooked {
            AUTO_CENTER.store(0, Ordering::Release);
            if !driving {
                BASE.store(0, Ordering::Release);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switches_take_the_usual_spellings_and_default_off() {
        for on in ["1", "true", "TRUE", " yes ", "on", "On"] {
            assert!(switch_on(Some(on)), "{on:?} must be on");
        }
        for off in ["0", "false", "no", "off", "", "auto", "2"] {
            assert!(!switch_on(Some(off)), "{off:?} must be off");
        }
        assert!(!switch_on(None));

        for off in ["0", "false", "FALSE", " no ", "off", "Off"] {
            assert_eq!(auto_center_mode(Some(off)), AutoCenter::Always, "{off:?}");
        }
        // Unset, or anything else: the title's own auto-center; `auto`: the
        // idle-delay mode.
        for on in ["1", "true", "on", "", "2"] {
            assert_eq!(auto_center_mode(Some(on)), AutoCenter::Off, "{on:?}");
        }
        assert_eq!(auto_center_mode(Some("auto")), AutoCenter::Auto);
        assert_eq!(auto_center_mode(None), AutoCenter::Off);
    }

    /// `auto` holds the camera free only while the mouse moved within the last
    /// 1.5 s; `0` always holds it; unset never does.
    #[test]
    fn only_auto_lets_the_title_center_again_after_the_idle_delay() {
        use std::time::Duration;
        let age = |ms| Some(Duration::from_millis(ms));
        assert!(
            !AutoCenter::Off.bypass(age(10)),
            "the title's own auto-center is never bypassed"
        );
        assert!(AutoCenter::Always.bypass(None), "0 holds it with no motion");
        assert!(AutoCenter::Auto.bypass(age(0)));
        assert!(AutoCenter::Auto.bypass(age(1_499)));
        assert!(
            !AutoCenter::Auto.bypass(age(1_500)),
            "1.5 s after the mouse stops, the title centers again"
        );
        assert!(!AutoCenter::Auto.bypass(age(5_000)));
        assert!(
            !AutoCenter::Auto.bypass(None),
            "the mouse never moved: the title's own"
        );
    }

    #[test]
    fn with_the_switch_off_the_pad_is_unchanged() {
        // `KEYBOARD_DRIVING` is off unless `install_if_asked` turned it on for
        // the title's build; nothing in this test binary does.
        assert!(!keyboard_driving());
        let pad = PadState {
            buttons: A | LEFT_SHOULDER,
            left_trigger: 0.25,
            right_trigger: 0.5,
            left_x: 0.5,
            left_y: -1.0,
            ..PadState::default()
        };
        let keys = [
            KeyState {
                virtual_key: b'W',
                ..KeyState::default()
            },
            KeyState {
                virtual_key: 0xA0,
                ..KeyState::default()
            },
        ];
        let mouse = PadState {
            right_trigger: 1.0,
            ..PadState::default()
        };
        // No read of the title, no change to the pad: today's behaviour.
        assert_eq!(seated(pad, &keys, mouse), pad);
    }

    #[cfg(windows)]
    #[test]
    fn only_the_supported_build_is_accepted() {
        assert!(build_supported(SUPPORTED_BUILD));
        assert!(build_supported(&SUPPORTED_BUILD.to_ascii_uppercase()));
        // A hash that only shares the prefix is another build.
        assert!(!build_supported(&SUPPORTED_BUILD[..16]));
        assert!(!build_supported(
            "0000000000000000000000000000000000000000000000000000000000000000"
        ));
        assert!(!build_supported(""));
    }

    #[test]
    fn the_seat_decision_follows_the_raw_fields() {
        // No player, or a player that is not a ped: on foot.
        assert_eq!(seat_from(SeatFacts::default()), Seat::None);
        assert_eq!(
            seat_from(SeatFacts {
                ped: true,
                ..SeatFacts::default()
            }),
            Seat::None
        );
        // In a car, boat or bike, at the wheel.
        assert_eq!(
            seat_from(SeatFacts {
                ped: true,
                in_vehicle: true,
                driver: true,
                aircraft: false,
            }),
            Seat::Driver
        );
        // Piloting an aircraft: keyboard driving leaves it alone.
        assert_eq!(
            seat_from(SeatFacts {
                ped: true,
                in_vehicle: true,
                driver: true,
                aircraft: true,
            }),
            Seat::AircraftPilot
        );
        // A vehicle, but not the driver's seat.
        assert_eq!(
            seat_from(SeatFacts {
                ped: true,
                in_vehicle: true,
                driver: false,
                aircraft: false,
            }),
            Seat::Passenger
        );
        // The aircraft flag alone never makes a seat: the driver check comes
        // first, and without a vehicle there is no seat at all.
        assert_eq!(
            seat_from(SeatFacts {
                ped: true,
                in_vehicle: true,
                driver: false,
                aircraft: true,
            }),
            Seat::Passenger
        );
        assert_eq!(
            seat_from(SeatFacts {
                ped: true,
                in_vehicle: false,
                driver: true,
                aircraft: true,
            }),
            Seat::None
        );
    }

    #[test]
    fn the_call_site_must_be_the_auto_center_call() {
        let site = 0x1_4000_0000usize + AUTO_CENTER_CALL_SITE;
        let target = 0x1_4000_0000usize + AUTO_CENTER_UPDATE;
        let call = call_to(site, target).expect("the call is in rel32 reach");
        assert_eq!(call.len(), 5);
        assert_eq!(call[0], 0xe8);
        // The one call, whatever the image base.
        assert!(is_call_to(&call, site, target));
        assert!(is_call_to(&call, site + 0x1_0000, target + 0x1_0000));
        // A different target, one byte off, or another opcode: refused.
        assert!(!is_call_to(&call, site, target + 1));
        assert!(!is_call_to(&call, site, target - 0x1000));
        assert!(!is_call_to(&call, site + 4, target));
        let mut other_opcode = call;
        other_opcode[0] = 0xe9;
        assert!(!is_call_to(&other_opcode, site, target));
        // A short or long read is refused, never padded.
        assert!(!is_call_to(&call[..4], site, target));
        assert!(!is_call_to(&[call.as_slice(), &[0]].concat(), site, target));
        assert!(!is_call_to(&[], site, target));
    }

    #[test]
    fn holding_the_auto_center_resets_its_springs_at_the_kept_heading() {
        // The auto-center is a struct of 0x180 bytes with its output pointer at
        // +0xe8; the springs sit at +0x48, +0x64, +0x80 and +0x9c.
        let mut center = vec![0u64; 0x40];
        let mut out = vec![0u64; 2];
        let ac = center.as_mut_ptr() as usize;
        let out_ptr = out.as_mut_ptr() as usize;
        // SAFETY: both are our allocations, large enough for the offsets used.
        unsafe {
            ((ac + 0xe8) as *mut u64).write_unaligned(out_ptr as u64);
            hold(ac as u64, 1.5, -0.25);
        }
        // SAFETY: `out` is four f32 of our allocation.
        let held = unsafe { std::slice::from_raw_parts(out.as_ptr().cast::<f32>(), 4) };
        assert_eq!(held, [1.5, -0.25, 0.0, 0.0]);
        let val = |off: usize| {
            // SAFETY: inside our allocation, 4-byte aligned offsets.
            unsafe { *((ac as *const u8).add(off) as *const f32) }
        };
        // The outputs and the two zeroed springs.
        assert_eq!(val(0xf0), 1.5);
        assert_eq!(val(0xf4), -0.25);
        for spring in [0x48, 0x64] {
            assert_eq!(val(spring), 0.0);
            assert_eq!(val(spring + 4), 0.0);
            assert_eq!(val(spring + 0x10), 0.0);
            assert_eq!(val(spring + 0x18), 1.0);
        }
        // The heading and pitch springs rest at the kept values.
        assert_eq!(val(0x80), 1.5);
        assert_eq!(val(0x9c), -0.25);
        assert_eq!(val(0x178), 0.0);
    }

    #[test]
    fn the_redirect_stub_saves_around_the_call_and_returns_after_the_target() {
        // A structural read of the code: the saved block is the callhook
        // `Regs`, `before` is called with it, and the update is jumped to
        // with the after stub in its return slot.
        let before = 0x1122_3344_5566_7788usize;
        let after = 0x8877_6655_4433_2211usize;
        let target = 0x1_400b_69900usize;
        let code = redirect_stub(before, after, target);
        assert_eq!(
            &code[..8],
            &[0x9c, 0x50, 0x51, 0x52, 0x41, 0x50, 0x41, 0x51][..]
        );
        assert!(
            code.windows(7)
                .any(|w| w == &[0x48, 0x8d, 0x8c, 0x24, 0x88, 0, 0][..])
        );
        // `mov rax, before ; call rax`.
        let at = code
            .windows(10)
            .position(|w| w[0] == 0x48 && w[1] == 0xb8 && &w[2..] == &before.to_le_bytes()[..])
            .expect("before's address");
        assert_eq!(&code[at + 10..at + 12], &[0xff, 0xd0][..]);
        // `mov rax, after ; mov [rsp], rax ; jmp [rip] ; target`.
        let at = code
            .windows(10)
            .position(|w| w[0] == 0x48 && w[1] == 0xb8 && &w[2..] == &after.to_le_bytes()[..])
            .expect("the after stub's address");
        assert_eq!(
            &code[at + 10..at + 20],
            &[0x48, 0x89, 0x04, 0x24, 0xff, 0x25, 0, 0, 0, 0][..]
        );
        assert_eq!(&code[at + 20..], &target.to_le_bytes()[..]);
        assert_eq!(code.len(), at + 28);
    }

    #[cfg(windows)]
    #[test]
    fn the_stub_runs_before_the_target_and_returns_to_the_caller() {
        use std::sync::Mutex;
        use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualFree,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        static SEEN: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
        static RETURNS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
        static AFTER: Mutex<Vec<u64>> = Mutex::new(Vec::new());

        unsafe extern "C" fn before(regs: *mut victory_loader::callhook::Regs) {
            // SAFETY: the stub's saved registers.
            let regs = unsafe { &mut *regs };
            SEEN.lock().unwrap().push((regs.rcx, regs.rdx));
            RETURNS.lock().unwrap().push(regs.ret);
        }
        unsafe extern "C" fn after(rax: u64, slot: *mut u64) {
            let ret = RETURNS.lock().unwrap().pop().expect("a taken return");
            AFTER.lock().unwrap().push(rax);
            // SAFETY: the after stub's slot on the stack.
            unsafe { *slot = ret };
        }
        unsafe extern "C" fn update(a: u64, b: u64) -> u64 {
            a * 10 + b
        }

        let page = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
        } as usize;
        assert_ne!(page, 0);
        let stub = victory_loader::callhook::after_stub(after).expect("after stub");
        let code = redirect_stub(
            before as *const () as usize,
            stub,
            update as *const () as usize,
        );
        // SAFETY: our own fresh page.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
            FlushInstructionCache(GetCurrentProcess(), page as *const _, code.len());
        }
        // The stub is entered by a call, as the patched call site enters it.
        let call: unsafe extern "C" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(page) };
        assert_eq!(unsafe { call(4, 2) }, 42);
        assert_eq!(*SEEN.lock().unwrap(), [(4, 2)]);
        assert_eq!(*AFTER.lock().unwrap(), [42]);
        // SAFETY: our allocation.
        unsafe { VirtualFree(page as *mut _, 0, MEM_RELEASE) };
    }
}
