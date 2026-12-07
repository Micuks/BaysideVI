//! Raw Input (`WM_INPUT`) mouse counts for the KB+M stand-in pad
//! (`VICTORY_KBM_GTA=1`, on by default; `VICTORY_MOUSE_RAW=0` forces the old
//! cursor path).
//!
//! Why: the cursor path reads `GetCursorPos` and re-centres the pointer with
//! `SetCursorPos` every poll. Windows has already applied pointer speed and
//! "enhance pointer precision" to that position, and each poll warps the
//! pointer. Raw Input reports the device's own relative counts, unaccelerated,
//! and needs no warp while it is live. Those counts feed the same right-stick
//! smoothing and the native camera's `add_motion` seam as the cursor deltas did.
//!
//! The sink is registered on the title window whose procedure
//! [`super::super::lifecycle`] hooks. Registration flags are zero (not
//! `RIDEV_INPUTSINK`) like upstream: mouse look only runs while our window is
//! foreground, so a background sink would collect counts the title cannot use.
//!
//! Ported from gamingwithhomie/larp mouse.rs (GPL-3.0-or-later).

/// Which source the locked mouse look is using for this session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Source {
    /// `GetCursorPos` deltas (+ `SetCursorPos` anchoring): today's path.
    #[default]
    Cursor,
    /// Raw Input device counts: no acceleration, no warp.
    Raw,
}

impl Source {
    /// Fallback decision: raw counts are only authoritative once the sink has
    /// registered and (this session, or an earlier one) delivered a packet.
    /// Otherwise the cursor path stays in charge, exactly as before.
    fn of(enabled: bool, registered: bool, proven: bool, seen: bool) -> Self {
        if enabled && registered && (proven || seen) {
            Self::Raw
        } else {
            Self::Cursor
        }
    }
}

/// One process-wide sink. The window procedure runs on the title's UI thread
/// and the 8 ms poll runs on the input thread; a mutex keeps the counters and
/// the registration state together. Critical sections are a few field reads,
/// no Win32 call except registration.
struct RawMouse {
    /// KB+M layer on and `VICTORY_MOUSE_RAW` not disabled.
    enabled: bool,
    /// `RegisterRawInputDevices` succeeded for `target`.
    registered: bool,
    /// A packet has arrived since the registration (kept across lock
    /// sessions so a proven sink is raw from the first poll).
    proven: bool,
    /// A packet has arrived in this lock session.
    seen: bool,
    dx: i32,
    dy: i32,
    /// The window the registration targets, so a recreated window re-registers.
    target: isize,
    /// Registration failed for `target`; the cursor path stays in charge.
    failed: bool,
    /// The source line for this lock session has been logged.
    source_logged: bool,
}

impl RawMouse {
    const fn new() -> Self {
        Self {
            enabled: false,
            registered: false,
            proven: false,
            seen: false,
            dx: 0,
            dy: 0,
            target: 0,
            failed: false,
            source_logged: false,
        }
    }

    fn source(&self) -> Source {
        Source::of(self.enabled, self.registered, self.proven, self.seen)
    }

    /// Adds one relative mouse report. Absolute reports (tablets, remote
    /// desktop) carry screen coordinates in `lLastX`/`lLastY`, not motion, so
    /// they are ignored; a relative report with no motion still proves the
    /// sink delivered. Returns whether counts were added.
    fn add_packet(&mut self, relative: bool, dx: i32, dy: i32) -> bool {
        if !relative {
            return false;
        }
        self.seen = true;
        self.proven = true;
        if dx == 0 && dy == 0 {
            return false;
        }
        self.dx = self.dx.saturating_add(dx);
        self.dy = self.dy.saturating_add(dy);
        true
    }

    /// The counts for this poll, or `None` while the cursor path owns the
    /// mouse. Once raw is live the result is `Some((0, 0))` on idle polls,
    /// which is what keeps the cursor from being warped between packets.
    fn take(&mut self) -> Option<(i32, i32)> {
        if self.source() != Source::Raw {
            self.dx = 0;
            self.dy = 0;
            return None;
        }
        if !self.source_logged {
            self.source_logged = true;
            tracing::info!(source = "raw-input", "mouse look pointer source");
        }
        Some((std::mem::take(&mut self.dx), std::mem::take(&mut self.dy)))
    }

    /// Starts a lock session. A sink that delivered before is raw at once;
    /// one that has not must prove itself first.
    fn begin(&mut self) {
        self.seen = false;
        self.dx = 0;
        self.dy = 0;
        self.source_logged = false;
        if !self.enabled {
            self.source_logged = true;
            tracing::info!(
                source = "cursor",
                reason = "VICTORY_MOUSE_RAW=0",
                "mouse look pointer source"
            );
        } else if self.registered && self.proven {
            self.source_logged = true;
            tracing::info!(source = "raw-input", "mouse look pointer source");
        }
    }

    /// Ends a lock session. If neither raw nor the switch explained the
    /// source, the sink never delivered and the cursor path was in use.
    fn end(&mut self) {
        self.dx = 0;
        self.dy = 0;
        if !self.source_logged {
            self.source_logged = true;
            if self.enabled && self.registered && !self.proven {
                tracing::info!(
                    source = "cursor",
                    reason = "raw input delivered no packets",
                    "mouse look pointer source"
                );
            }
        }
    }

    /// The overlay menu, Free-Cam or the phone took the mouse: drop counts
    /// that must not replay as a view jump later. The source stays proven.
    fn pause(&mut self) {
        self.dx = 0;
        self.dy = 0;
    }
}

#[cfg(windows)]
mod imp {
    use std::mem::MaybeUninit;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard};

    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
        RID_INPUT, RIM_TYPEMOUSE, RegisterRawInputDevices,
    };

    use super::RawMouse;

    /// HID usage page generic, usage mouse.
    const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
    const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;

    static STATE: Mutex<RawMouse> = Mutex::new(RawMouse::new());
    /// Set only after a successful registration: the window procedure's one
    /// atomic check keeps handler work at zero while the sink is not live.
    static LIVE: AtomicBool = AtomicBool::new(false);

    fn lock() -> MutexGuard<'static, RawMouse> {
        STATE.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `VICTORY_MOUSE_RAW` is on by default; only an explicit false value
    /// forces the old cursor path. A typo stays on: it must not silently
    /// change the mouse.
    fn raw_enabled(value: Option<&str>) -> bool {
        value.is_none_or(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
    }

    fn enabled() -> bool {
        super::super::gta_kbm() && raw_enabled(std::env::var("VICTORY_MOUSE_RAW").ok().as_deref())
    }

    /// Registers the sink for `hwnd` once per window. Returns whether raw
    /// input is (already) live.
    pub fn ensure(hwnd: isize) -> bool {
        if !enabled() {
            return false;
        }
        let mut raw = lock();
        raw.enabled = true;
        if raw.registered && raw.target == hwnd {
            return true;
        }
        // One attempt per window, like upstream: a failure falls back to the
        // cursor instead of retrying (and logging) every 8 ms poll.
        if raw.failed && raw.target == hwnd {
            return false;
        }
        let device = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_GENERIC,
            usUsage: HID_USAGE_GENERIC_MOUSE,
            dwFlags: 0,
            hwndTarget: hwnd as HWND,
        };
        // SAFETY: one initialized device, its size, and a window of ours.
        let ok = unsafe { RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) };
        if ok == 0 {
            raw.registered = false;
            raw.target = hwnd;
            raw.failed = true;
            raw.source_logged = true;
            LIVE.store(false, Ordering::Release);
            tracing::info!(
                source = "cursor",
                reason = "raw input registration failed",
                "mouse look pointer source"
            );
            false
        } else {
            // A new target keeps a proven sink proven: re-registering must not
            // send the next poll back to the (stale) cursor anchor.
            raw.registered = true;
            raw.target = hwnd;
            raw.failed = false;
            LIVE.store(true, Ordering::Release);
            true
        }
    }

    /// Feed one `WM_INPUT` message. Called from the title window's procedure;
    /// never consumes the message.
    pub fn input(lparam: isize) {
        if !LIVE.load(Ordering::Relaxed) {
            return;
        }
        if !super::super::CURSOR_LOCKED.load(Ordering::Relaxed) {
            return;
        }
        // The overlay menu, Free-Cam or the phone owns the pointer: do not
        // bank motion the title will not use.
        if super::super::overlay_captured()
            || victory_gpu::overlay::feed::menu_open()
            || victory_gpu::overlay::feed::freecam_enabled()
        {
            let mut raw = lock();
            raw.pause();
            return;
        }
        let mut data = MaybeUninit::<RAWINPUT>::zeroed();
        let mut size = size_of::<RAWINPUT>() as u32;
        // SAFETY: the message's HRAWINPUT, room for one RAWINPUT, and the
        // header size the API documents.
        let got = unsafe {
            GetRawInputData(
                lparam as HRAWINPUT,
                RID_INPUT,
                data.as_mut_ptr().cast(),
                &mut size,
                size_of::<RAWINPUTHEADER>() as u32,
            )
        };
        if got == u32::MAX {
            return;
        }
        // SAFETY: `GetRawInputData` wrote a RAWINPUT when it did not fail.
        let data = unsafe { data.assume_init() };
        if data.header.dwType != RIM_TYPEMOUSE {
            return;
        }
        // SAFETY: the header says this union arm is the mouse.
        let mouse = unsafe { data.data.mouse };
        let relative = (mouse.usFlags & MOUSE_MOVE_ABSOLUTE) == 0;
        let mut raw = lock();
        if raw.enabled && raw.registered {
            raw.add_packet(relative, mouse.lLastX, mouse.lLastY);
        }
    }

    pub fn begin() {
        let on = enabled();
        let mut raw = lock();
        raw.enabled = on;
        raw.begin();
    }

    pub fn end() {
        lock().end();
    }

    pub fn pause() {
        lock().pause();
    }

    pub fn take() -> Option<(i32, i32)> {
        if !LIVE.load(Ordering::Relaxed) {
            return None;
        }
        lock().take()
    }

    #[cfg(test)]
    mod tests {
        use super::super::Source;
        use super::*;

        fn sink() -> RawMouse {
            RawMouse {
                enabled: true,
                registered: true,
                ..RawMouse::new()
            }
        }

        #[test]
        fn switch_is_on_by_default_and_only_false_values_turn_it_off() {
            assert!(raw_enabled(None));
            for on in ["1", "true", "yes", "on", " TRUE ", "banana", ""] {
                assert!(raw_enabled(Some(on)), "{on:?} must keep raw input on");
            }
            for off in ["0", "false", "no", "off", " OFF ", "0\n"] {
                assert!(!raw_enabled(Some(off)), "{off:?} must force the cursor");
            }
        }

        #[test]
        fn relative_packets_accumulate_and_absolute_reports_are_ignored() {
            let mut raw = sink();
            assert!(raw.add_packet(true, 3, -2));
            assert!(raw.add_packet(true, -1, 5));
            assert_eq!((raw.dx, raw.dy), (2, 3));
            assert!(raw.proven && raw.seen);

            assert!(!raw.add_packet(false, 1000, 1000));
            assert_eq!(
                (raw.dx, raw.dy),
                (2, 3),
                "absolute coordinates are not motion"
            );

            // A relative report with no motion is still proof the sink works.
            let mut fresh = sink();
            assert!(!fresh.add_packet(true, 0, 0));
            assert!(fresh.proven && fresh.seen);
            assert_eq!((fresh.dx, fresh.dy), (0, 0));
        }

        #[test]
        fn fallback_keeps_the_cursor_until_raw_has_delivered() {
            assert_eq!(Source::of(false, true, true, true), Source::Cursor);
            assert_eq!(Source::of(true, false, true, true), Source::Cursor);
            assert_eq!(Source::of(true, true, false, false), Source::Cursor);
            assert_eq!(Source::of(true, true, true, false), Source::Raw);
            assert_eq!(Source::of(true, true, false, true), Source::Raw);

            let mut raw = RawMouse::new();
            assert_eq!(raw.source(), Source::Cursor);
            raw.enabled = true;
            raw.registered = true;
            assert_eq!(raw.source(), Source::Cursor);
            raw.add_packet(true, 1, 0);
            assert_eq!(raw.source(), Source::Raw);
        }

        #[test]
        fn take_hands_out_counts_and_then_idle_zeroes() {
            let mut raw = sink();
            assert_eq!(
                raw.take(),
                None,
                "before a packet the cursor owns the mouse"
            );
            raw.add_packet(true, 4, -6);
            assert_eq!(raw.take(), Some((4, -6)));
            assert_eq!(raw.take(), Some((0, 0)), "raw stays live on idle polls");
            raw.add_packet(true, -2, 1);
            assert_eq!(raw.take(), Some((-2, 1)));
        }

        #[test]
        fn pause_drops_banked_counts_but_keeps_the_source() {
            let mut raw = sink();
            raw.add_packet(true, 7, 8);
            raw.pause();
            assert_eq!(raw.take(), Some((0, 0)));
            assert_eq!(raw.source(), Source::Raw);
        }

        #[test]
        fn a_proven_sink_is_raw_from_the_first_poll() {
            let mut raw = sink();
            raw.add_packet(true, 1, 1);
            raw.begin();
            assert_eq!(raw.source(), Source::Raw);
            assert_eq!(raw.take(), Some((0, 0)));
            assert!(!raw.add_packet(false, 9, 9));
        }
    }
}

#[cfg(windows)]
pub(super) use imp::{begin, end, ensure, input, pause, take};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_defaults_to_the_cursor() {
        assert_eq!(Source::default(), Source::Cursor);
    }

    #[test]
    fn a_disabled_sink_reports_the_cursor_even_when_packets_arrived() {
        let mut raw = RawMouse::new();
        raw.enabled = false;
        raw.registered = true;
        raw.seen = true;
        raw.proven = true;
        assert_eq!(raw.source(), Source::Cursor);
        assert_eq!(raw.take(), None);
    }
}
