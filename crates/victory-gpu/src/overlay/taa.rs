//! The title's own temporal anti-aliasing, off while an external upscaler
//! answers in its place (`VICTORY_KEEP_GAME_TAA=1` keeps it).
//!
//! With NVIDIA DLSS or AMD FSR active, the upscaler already does the
//! temporal filtering from the same jittered frames; the title's own TAA
//! pass on top of it filters them a second time (and adds its own jitter on
//! the upscaler's), which softens the picture and can ghost. So while one of
//! our upscalers answers the title's FidelityFX imports
//! ([`external_active`]), the layer holds the title's `taa` level at 0 --
//! no TAA, no jitter -- unless the user set that level themselves (the
//! overlay's Graphics tab, or `VICTORY_TITLE_QUALITY=taa=N`) or asked for
//! the title's pass to stay with `VICTORY_KEEP_GAME_TAA`
//! (`1`/`true`/`on`/`yes`, case ignored; off by default).
//!
//! The precedence is the one of the upstream patch: an explicit level wins
//! over the bypass, the bypass wins over the title's own (1), and no other
//! knob is touched.
//!
//! Ported from gamingwithhomie/larp #518 (GPL-3.0-or-later).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};

/// The title's `taa` member, by the name it has in
/// `victory_loader::title_quality::KNOBS`.
pub const TAA: &str = "taa";

/// `VICTORY_KEEP_GAME_TAA`: defaults to **on** (`true`) because forcing
/// `taa = 0` at runtime through the title's `settings_request` crashes inside
/// the title's settings-changed listener (`+0x577d3fa` → `+0x577d480`,
/// dereferencing a null context `[rsi + 0xc68]`) when PC FSR/DLSS is active.
/// Set `VICTORY_KEEP_GAME_TAA=0` (`0`/`false`/`off`/`no`) to opt in to the
/// automatic bypass.
pub fn keep_game_taa() -> bool {
    static KEEP: OnceLock<bool> = OnceLock::new();
    *KEEP.get_or_init(|| !switch_off(std::env::var("VICTORY_KEEP_GAME_TAA").ok().as_deref()))
}

/// Whether the switch's text (`VICTORY_KEEP_GAME_TAA`) explicitly disables keeping game TAA.
fn switch_off(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        let v = v.trim();
        v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("no")
    })
}

/// Whether an external upscaler answers in place of the title's own: the
/// overlay has a name for one only when a provider of ours
/// (`victory_hle::modules::fidelityfx`) served the title's FidelityFX
/// imports, so a run with none is the title's own upscaler, which is not
/// external.
///
/// (Upstream also counts DittoSR; this tree has no DittoSR provider.)
pub fn external_active() -> bool {
    super::upscaler_named()
}

/// The level the user chose for the `taa` knob this run, `None` if they did
/// not: from the overlay's menu, or from `VICTORY_TITLE_QUALITY=taa=N` at
/// launch.
static CHOSEN: AtomicI32 = AtomicI32::new(-1);

/// The `taa` level the user chose, if any.
pub fn chosen() -> Option<u32> {
    match CHOSEN.load(Relaxed) {
        -1 => None,
        level => u32::try_from(level).ok(),
    }
}

/// Records the user's own `taa` choice: it wins over the bypass from then
/// on, and after the title puts another level back.
pub fn choose(level: u32) {
    CHOSEN.store(i32::try_from(level).unwrap_or(i32::MAX), Relaxed);
}

/// The value the layer writes into a setting named `key`: the user's
/// explicit level if they set one; otherwise 0 for the title's `taa` while
/// an external upscaler answers and `VICTORY_KEEP_GAME_TAA` is off;
/// otherwise nothing (the title's own value stands).
///
/// The rule of larp-hle's `effective_block_value`, ported (larp #518).
pub fn forced_value(key: &str, explicit: Option<f64>, external_upscaler: bool, keep_taa: bool) -> Option<f64> {
    if explicit.is_some() {
        return explicit;
    }
    if key == TAA && external_upscaler && !keep_taa {
        return Some(0.0);
    }
    None
}

/// Whether the title's TAA is the layer's to turn off: an external upscaler
/// answers, the user did not choose a level, and the opt-out is off.
pub fn bypasses(explicit: bool, external_upscaler: bool, keep_taa: bool) -> bool {
    !explicit && external_upscaler && !keep_taa
}

/// [`bypasses`] as the run stands now.
pub fn bypassing() -> bool {
    bypasses(chosen().is_some(), external_active(), keep_game_taa())
}

/// What the layer wants the title's `taa` to hold now (`None`: nothing to
/// say): the user's own level, or 0 while [`bypassing`].
pub fn forced_taa() -> Option<u32> {
    forced_value(TAA, chosen().map(f64::from), external_active(), keep_game_taa()).map(|v| v as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_defaults_to_keep_and_0_false_off_or_no_opts_in_to_bypass() {
        assert!(!switch_off(None), "unset keeps game TAA (avoids +0x577d480 crash)");
        for off in ["0", " 0 ", "false", "FALSE", " off ", "off", "No"] {
            assert!(switch_off(Some(off)), "{off:?} opts in to bypass");
        }
        for keep in ["", "1", "true", "on", "yes", "2", "offx", "falsex"] {
            assert!(!switch_off(Some(keep)), "{keep:?} keeps game TAA");
        }
    }

    #[test]
    fn an_external_upscaler_forces_taa_to_0() {
        // DLSS or FSR answers: the title's TAA is 0, no TAA and no jitter.
        assert_eq!(forced_value(TAA, None, true, false), Some(0.0));
        // The title's own upscaler leaves the title's default (1) alone.
        assert_eq!(forced_value(TAA, None, false, false), None);
        // No other setting is touched.
        assert_eq!(forced_value("sharpen", None, true, false), None);
        assert_eq!(forced_value("directionalShadowQuality", None, true, false), None);
        assert!(bypasses(false, true, false));
        assert!(!bypasses(false, false, false));
    }

    #[test]
    fn an_explicit_taa_choice_wins() {
        // The menu's or VICTORY_TITLE_QUALITY's level, whatever it is.
        assert_eq!(forced_value(TAA, Some(1.0), true, false), Some(1.0));
        assert_eq!(forced_value(TAA, Some(2.0), true, false), Some(2.0));
        assert_eq!(forced_value(TAA, Some(0.0), true, false), Some(0.0));
        assert!(!bypasses(true, true, false));
    }

    #[test]
    fn keep_game_taa_wins() {
        // VICTORY_KEEP_GAME_TAA=1: the title's pass stays even with DLSS or FSR.
        assert_eq!(forced_value(TAA, None, true, true), None);
        assert!(!bypasses(false, true, true));
        // An explicit level still stands on its own.
        assert_eq!(forced_value(TAA, Some(2.0), true, true), Some(2.0));
    }
}
